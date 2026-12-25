use std::{
    fs,
    io::Cursor,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc,
    },
    time::Duration,
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use image::{DynamicImage, GenericImageView, ImageBuffer, ImageFormat, Rgba};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    sync::oneshot,
};
use waldo_action::{ActionExecution, ActionExecutionFailure, ActionExecutor};
use waldo_controller::ExecutionToken;
use waldo_mcp::McpServer;
use waldo_niri::{NiriSnapshot, SessionInspector};
use waldo_protocol::{
    Action, ErrorCode, LogicalPoint, LogicalRect, OutputId, OutputState, OutputTransform,
    ProtocolError, StopReason,
};
use waldo_screencopy::{Capture, CaptureError, ScreenCapturer};
use waldo_service::ControllerService;

static NEXT_PATH: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy)]
struct FixedInspector;

impl SessionInspector for FixedInspector {
    fn inspect(&self, _include_windows: bool) -> Result<NiriSnapshot, waldo_niri::InspectionError> {
        let mut snapshot = NiriSnapshot::unavailable("MCP test session");
        snapshot.outputs = vec![OutputState {
            id: OutputId("DP-1".into()),
            name: "DP-1".into(),
            logical_bounds: LogicalRect {
                origin: LogicalPoint { x: 0.0, y: 0.0 },
                width: 1920.0,
                height: 1080.0,
            },
            pixel_size: Some(waldo_protocol::PixelSize {
                width: 1920,
                height: 1080,
            }),
            scale: 1.0,
            transform: OutputTransform::Normal,
            focused: true,
        }];
        Ok(snapshot)
    }
}

#[derive(Clone, Copy)]
struct GridInspector;

impl SessionInspector for GridInspector {
    fn inspect(&self, _include_windows: bool) -> Result<NiriSnapshot, waldo_niri::InspectionError> {
        let mut snapshot = NiriSnapshot::unavailable("MCP grid session");
        snapshot.outputs = vec![OutputState {
            id: OutputId("GRID-1".into()),
            name: "GRID-1".into(),
            logical_bounds: LogicalRect {
                origin: LogicalPoint { x: 0.0, y: 0.0 },
                width: 2560.0,
                height: 1440.0,
            },
            pixel_size: Some(waldo_protocol::PixelSize {
                width: 2560,
                height: 1440,
            }),
            scale: 1.0,
            transform: OutputTransform::Normal,
            focused: true,
        }];
        Ok(snapshot)
    }
}

#[derive(Clone, Copy)]
struct FixedCapturer;

fn encoded_image(width: u32, height: u32, pixel: impl Fn(u32, u32) -> Rgba<u8>) -> Vec<u8> {
    let mut png = Cursor::new(Vec::new());
    DynamicImage::ImageRgba8(ImageBuffer::from_fn(width, height, pixel))
        .write_to(&mut png, ImageFormat::Png)
        .unwrap();
    png.into_inner()
}

impl ScreenCapturer for FixedCapturer {
    fn available(&self) -> bool {
        true
    }

    fn capture_output(&self, _output_name: &str) -> Result<Capture, CaptureError> {
        Ok(Capture {
            png: encoded_image(4, 2, |x, y| Rgba([x as u8, y as u8, 0x80, 0xff])),
            width: 4,
            height: 2,
            captured_at_unix_ms: 1,
        })
    }

    fn capture_region(
        &self,
        output_name: &str,
        _x: i32,
        _y: i32,
        _width: i32,
        _height: i32,
    ) -> Result<Capture, CaptureError> {
        self.capture_output(output_name)
    }
}

struct GridCapturer {
    before: Vec<u8>,
    after: Vec<u8>,
    calls: AtomicUsize,
}

impl ScreenCapturer for GridCapturer {
    fn available(&self) -> bool {
        true
    }

    fn capture_output(&self, _output_name: &str) -> Result<Capture, CaptureError> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(Capture {
            png: if call == 0 {
                self.before.clone()
            } else {
                self.after.clone()
            },
            width: 2560,
            height: 1440,
            captured_at_unix_ms: call as u64 + 1,
        })
    }

    fn capture_region(
        &self,
        output_name: &str,
        _x: i32,
        _y: i32,
        _width: i32,
        _height: i32,
    ) -> Result<Capture, CaptureError> {
        self.capture_output(output_name)
    }
}

struct RecordingExecutor {
    actions: Arc<Mutex<Vec<Action>>>,
}

impl ActionExecutor for RecordingExecutor {
    fn execute(
        &self,
        action: &Action,
        _cancellation: &ExecutionToken,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        self.actions.lock().unwrap().push(action.clone());
        Ok(waldo_protocol::ActionRoute::VirtualPointer.into())
    }

    fn supports(&self, route: waldo_protocol::ActionRoute) -> bool {
        route == waldo_protocol::ActionRoute::VirtualPointer
    }
}

struct BlockingExecutor {
    started: mpsc::Sender<()>,
    finished: Arc<AtomicBool>,
}

impl ActionExecutor for BlockingExecutor {
    fn execute(
        &self,
        _action: &Action,
        cancellation: &ExecutionToken,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        let _ = self.started.send(());
        while !cancellation.is_cancelled() {
            std::thread::sleep(Duration::from_millis(2));
        }
        self.finished.store(true, Ordering::Release);
        Err(ActionExecutionFailure::not_executed(ProtocolError {
            code: ErrorCode::Cancelled,
            message: "cancelled by MCP Stop request".into(),
            retryable: true,
        }))
    }
}

fn test_socket() -> PathBuf {
    std::env::temp_dir()
        .join(format!(
            "waldo-mcp-test-{}-{}",
            std::process::id(),
            NEXT_PATH.fetch_add(1, Ordering::Relaxed)
        ))
        .join("controller.sock")
}

async fn send(writer: &mut (impl tokio::io::AsyncWrite + Unpin), value: Value) {
    writer
        .write_all(format!("{value}\n").as_bytes())
        .await
        .unwrap();
}

async fn receive(
    reader: &mut tokio::io::Lines<BufReader<impl tokio::io::AsyncRead + Unpin>>,
) -> Value {
    serde_json::from_str(&reader.next_line().await.unwrap().unwrap()).unwrap()
}

/// What an agent sends `permission` where the person has said that it may use
/// one of their things.
fn told_it_may(subject: &str, term: &str) -> Value {
    json!({"said": [{
        "exact_words": "Yes, you may use it.",
        "meaning": "gives_permission",
        "subjects": [subject],
        "term": term
    }]})
}

/// Opens a session as [`open_session_unpermitted`] does, for an agent whose
/// person has said it may use their live desktop.
async fn open_session(
    writer: &mut (impl tokio::io::AsyncWrite + Unpin),
    reader: &mut tokio::io::Lines<BufReader<impl tokio::io::AsyncRead + Unpin>>,
) {
    open_session_unpermitted(writer, reader).await;
    send(
        writer,
        json!({"jsonrpc":"2.0","id":"permitted","method":"tools/call","params":{
            "name":"permission","arguments":told_it_may("live_desktop", "once")
        }}),
    )
    .await;
    let permitted = receive(reader).await;
    assert_eq!(
        permitted["result"]["structuredContent"]["live_desktop"], "once",
        "{permitted}"
    );
}

/// Opens a session at an earlier MCP revision, as Claude Code and the Codex
/// CLI do: `initialize` with the client's metadata, then
/// `notifications/initialized`.
async fn open_session_unpermitted(
    writer: &mut (impl tokio::io::AsyncWrite + Unpin),
    reader: &mut tokio::io::Lines<BufReader<impl tokio::io::AsyncRead + Unpin>>,
) {
    send(
        writer,
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
            "protocolVersion":"2025-06-18",
            "capabilities":{},
            "clientInfo":{"name":"waldo-test","version":"1"}
        }}),
    )
    .await;
    let initialized = receive(reader).await;
    assert_eq!(initialized["id"], 1);
    assert_eq!(initialized["result"]["protocolVersion"], "2025-06-18");
    send(
        writer,
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
    )
    .await;
}

#[tokio::test]
async fn invalid_tool_arguments_are_structured_and_do_not_touch_controller_state() {
    let path = test_socket();
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let service = ControllerService::bind_with_all_backends(
        &path,
        Duration::from_secs(30),
        Arc::new(FixedInspector),
        Arc::new(FixedCapturer),
        Arc::new(RecordingExecutor {
            actions: Arc::clone(&recorded),
        }),
    )
    .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let service_task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));

    let (mut client_writer, server_reader) = tokio::io::duplex(64 * 1024);
    let (server_writer, client_reader) = tokio::io::duplex(128 * 1024);
    let server = McpServer::new(path.clone());
    let mcp_task = tokio::spawn(async move { server.run(server_reader, server_writer).await });
    let mut client_reader = BufReader::new(client_reader).lines();

    open_session(&mut client_writer, &mut client_reader).await;

    for (id, name, arguments, detail) in [
        (
            2,
            "query",
            json!({"include_windows": false, "desktop": {"type": "live"}, "future_field": true}),
            None,
        ),
        (
            3,
            "act",
            json!({
                "observation_id": 1,
                "actions": [{"type": "future_action"}],
                "verification": []
            }),
            None,
        ),
        (4, "stop", json!({"unexpected": true}), None),
        (
            5,
            "query",
            json!({"include_windows": false, "desktop": {"type": "existing", "desktop_id": "rampant1-badger"}}),
            Some((
                "rampant1-badger",
                "two words joined by a hyphen, such as rampant-badger",
            )),
        ),
        (
            6,
            "query",
            json!({"include_windows": false, "desktop": {"type": "existing", "desktop_id": "rampant-badgr"}}),
            Some(("rampant-badgr", "its words are not Waldo's")),
        ),
    ] {
        send(
            &mut client_writer,
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": {"name": name, "arguments": arguments}
            }),
        )
        .await;
        let response = receive(&mut client_reader).await;
        assert_eq!(response["id"], id);
        assert_eq!(response["result"]["isError"], true);
        assert_eq!(
            response["result"]["structuredContent"]["error"]["code"],
            "invalid_request"
        );
        assert_eq!(
            response["result"]["structuredContent"]["error"]["retryable"],
            false
        );
        let message = response["result"]["structuredContent"]["error"]["message"]
            .as_str()
            .unwrap();
        assert_eq!(
            response["result"]["content"],
            json!([{ "type": "text", "text": format!("invalid_request: {message}") }])
        );
        if let Some((code, reason)) = detail {
            for expected in [code, reason, "desktop_id", "waldo desktops"] {
                assert!(message.contains(expected), "{message}");
            }
        }
    }

    send(
        &mut client_writer,
        json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {"name": "query", "arguments": {"include_windows": false, "desktop": {"type": "live"}}}
        }),
    )
    .await;
    let queried = receive(&mut client_reader).await;
    assert_eq!(queried["id"], 7);
    assert_eq!(
        queried["result"]["structuredContent"]["result"]["driving_session"],
        Value::Null
    );
    assert!(recorded.lock().unwrap().is_empty());

    drop(client_writer);
    mcp_task.await.unwrap().unwrap();
    shutdown_tx.send(()).unwrap();
    service_task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn stop_overtakes_and_quiesces_an_active_mcp_act() {
    let path = test_socket();
    let (started_tx, started_rx) = mpsc::channel();
    let finished = Arc::new(AtomicBool::new(false));
    let service = ControllerService::bind_with_all_backends(
        &path,
        Duration::from_secs(30),
        Arc::new(FixedInspector),
        Arc::new(FixedCapturer),
        Arc::new(BlockingExecutor {
            started: started_tx,
            finished: Arc::clone(&finished),
        }),
    )
    .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let service_task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));

    let (mut client_writer, server_reader) = tokio::io::duplex(64 * 1024);
    let (server_writer, client_reader) = tokio::io::duplex(512 * 1024);
    let server = McpServer::new(path.clone());
    let mcp_task = tokio::spawn(async move { server.run(server_reader, server_writer).await });
    let mut client_reader = BufReader::new(client_reader).lines();

    open_session(&mut client_writer, &mut client_reader).await;

    send(
        &mut client_writer,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "observe",
                "arguments": {
                    "source": { "type": "output", "output_id": "DP-1" },
                    "continue_from": null,
                    "include_accessibility": false,
                    "desktop": { "type": "live" }
                }
            }
        }),
    )
    .await;
    let observed = receive(&mut client_reader).await;
    assert_eq!(observed["id"], 2);
    assert_eq!(observed["result"]["content"][1]["type"], "image");
    let observation_id = observed["result"]["structuredContent"]["observation"]["id"].clone();

    send(
        &mut client_writer,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "act",
                "arguments": {
                    "observation_id": observation_id,
                    "actions": [{
                        "type": "key_chord",
                        "keys": ["Return"]
                    }],
                    "verification": []
                }
            }
        }),
    )
    .await;
    tokio::task::spawn_blocking(move || started_rx.recv_timeout(Duration::from_secs(30)))
        .await
        .unwrap()
        .unwrap();
    send(
        &mut client_writer,
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": { "name": "stop", "arguments": {} }
        }),
    )
    .await;

    let first = receive(&mut client_reader).await;
    let second = receive(&mut client_reader).await;
    let responses = [first, second];
    let acted = responses
        .iter()
        .find(|response| response["id"] == 3)
        .expect("Act response is returned");
    assert_eq!(
        acted["result"]["structuredContent"]["result"]["stop_reason"],
        serde_json::to_value(StopReason::Cancelled).unwrap()
    );
    assert_eq!(
        acted["result"]["structuredContent"]["result"]["application_outcome"],
        "inconclusive"
    );
    assert!(
        acted["result"]["structuredContent"]["result"]["completion_evidence"]["frame_state"]
            .is_string()
    );
    assert!(responses.iter().any(|response| response["id"] == 4));
    assert!(finished.load(Ordering::Acquire));

    drop(client_writer);
    mcp_task.await.unwrap().unwrap();
    shutdown_tx.send(()).unwrap();
    service_task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn resized_model_grid_maps_to_the_exact_final_pointer_consumer() {
    let path = test_socket();
    let colour = |x: u32, y: u32| {
        let column = x / 512;
        let row = y / 480;
        let cell = column + row * 5;
        Rgba([
            (cell * 29 + 17) as u8,
            (cell * 13 + 61) as u8,
            (cell * 7 + 101) as u8,
            0xff,
        ])
    };
    let before = encoded_image(2560, 1440, colour);
    let after = encoded_image(2560, 1440, |x, y| {
        if x == 0 && y == 0 {
            Rgba([0xff, 0xff, 0xff, 0xff])
        } else {
            colour(x, y)
        }
    });
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let service = ControllerService::bind_with_all_backends(
        &path,
        Duration::from_secs(30),
        Arc::new(GridInspector),
        Arc::new(GridCapturer {
            before,
            after,
            calls: AtomicUsize::new(0),
        }),
        Arc::new(RecordingExecutor {
            actions: Arc::clone(&recorded),
        }),
    )
    .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let service_task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let (mut client_writer, server_reader) = tokio::io::duplex(64 * 1024);
    let (server_writer, client_reader) = tokio::io::duplex(2 * 1024 * 1024);
    let server = McpServer::new(path.clone());
    let mcp_task = tokio::spawn(async move { server.run(server_reader, server_writer).await });
    let mut client_reader = BufReader::new(client_reader).lines();

    open_session(&mut client_writer, &mut client_reader).await;
    send(
        &mut client_writer,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "observe",
                "arguments": {
                    "source": { "type": "output", "output_id": "GRID-1" },
                    "continue_from": null,
                    "include_accessibility": false,
                    "desktop": { "type": "live" }
                }
            }
        }),
    )
    .await;
    let observed = receive(&mut client_reader).await;
    assert_eq!(observed["result"]["content"][1]["mimeType"], "image/webp");
    let delivered_webp = BASE64
        .decode(observed["result"]["content"][1]["data"].as_str().unwrap())
        .unwrap();
    let delivered =
        image::load_from_memory_with_format(&delivered_webp, ImageFormat::WebP).unwrap();
    assert_eq!(delivered.dimensions(), (2000, 1125));
    let mapping = &observed["result"]["structuredContent"]["observation"]["coordinates"];
    assert_eq!(
        mapping["source_pixels"],
        json!({"width": 2560, "height": 1440})
    );
    assert_eq!(
        mapping["model_image_pixels"],
        json!({"width": 2000, "height": 1125})
    );

    let model_x = 3.5 * 2000.0 / 5.0;
    let model_y = 1.5 * 1125.0 / 3.0;
    let target = LogicalPoint {
        x: model_x * 2560.0 / 2000.0,
        y: model_y * 1440.0 / 1125.0,
    };
    let sampled = delivered
        .to_rgba8()
        .get_pixel(model_x as u32, model_y as u32)
        .0;
    assert_eq!(sampled, colour(3 * 512 + 256, 480 + 240).0);
    let observation_id = observed["result"]["structuredContent"]["observation"]["id"].clone();
    send(
        &mut client_writer,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "act",
                "arguments": {
                    "observation_id": observation_id,
                    "actions": [{
                        "type": "pointer_click",
                        "position": {"x": target.x, "y": target.y},
                        "button": "primary",
                        "count": 1
                    }],
                    "verification": []
                }
            }
        }),
    )
    .await;
    let acted = receive(&mut client_reader).await;
    assert_eq!(acted["id"], 3);
    assert_eq!(
        recorded.lock().unwrap().as_slice(),
        &[Action::PointerClick {
            position: target,
            button: waldo_protocol::PointerButton::Primary,
            count: 1,
        }]
    );

    drop(client_writer);
    mcp_task.await.unwrap().unwrap();
    shutdown_tx.send(()).unwrap();
    service_task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn binary_resolves_image_settings_and_reports_what_it_delivered() {
    let directory =
        std::env::temp_dir().join(format!("waldo-mcp-image-edge-{}", std::process::id()));
    fs::create_dir_all(directory.join("waldo")).unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(
        directory.join("waldo/settings"),
        "WALDO_MODEL_IMAGE_MAX_EDGE=640\n",
    )
    .unwrap();
    let path = directory.join("controller.sock");
    let png = encoded_image(2560, 1440, |_, _| Rgba([17, 61, 101, 255]));
    let service = ControllerService::bind_with_all_backends(
        &path,
        Duration::from_secs(30),
        Arc::new(GridInspector),
        Arc::new(GridCapturer {
            before: png.clone(),
            after: png,
            calls: AtomicUsize::new(0),
        }),
        Arc::new(RecordingExecutor {
            actions: Arc::new(Mutex::new(Vec::new())),
        }),
    )
    .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let service_task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    for (environment, format, expected) in [
        (None, None, (640, 360)),
        (Some("1280"), Some("webp"), (1280, 720)),
        (Some("3000"), None, (2560, 1440)),
        (Some("1280"), Some("png"), (1280, 720)),
        (Some("3000"), Some("png"), (2560, 1440)),
    ] {
        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_waldo-mcp"));
        command
            .env("XDG_CONFIG_HOME", &directory)
            .env("WALDO_SOCKET_PATH", &path)
            .env_remove("WALDO_MODEL_IMAGE_MAX_EDGE")
            .env_remove("WALDO_MODEL_IMAGE_FORMAT")
            .env_remove("WALDO_MODEL_IMAGE_MAX_BYTES")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true);
        if let Some(value) = environment {
            command.env("WALDO_MODEL_IMAGE_MAX_EDGE", value);
        }
        if let Some(value) = format {
            command.env("WALDO_MODEL_IMAGE_FORMAT", value);
        }
        let mut child = command.spawn().unwrap();
        let mut writer = child.stdin.take().unwrap();
        let mut reader = BufReader::new(child.stdout.take().unwrap()).lines();
        open_session(&mut writer, &mut reader).await;
        send(
            &mut writer,
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
        )
        .await;
        assert_eq!(
            receive(&mut reader).await["result"]["tools"]
                .as_array()
                .unwrap()
                .len(),
            5
        );
        send(&mut writer, json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"observe","arguments":{"source":{"type":"output","output_id":"GRID-1"},"continue_from":null,"include_accessibility":false,"desktop":{"type":"live"}}}})).await;
        let response = receive(&mut reader).await;
        let (mime_type, format) = match format {
            Some("png") => ("image/png", ImageFormat::Png),
            _ => ("image/webp", ImageFormat::WebP),
        };
        assert_eq!(response["result"]["content"][1]["mimeType"], mime_type);
        let picture = BASE64
            .decode(response["result"]["content"][1]["data"].as_str().unwrap())
            .unwrap();
        let delivered = image::load_from_memory_with_format(&picture, format).unwrap();
        assert_eq!(
            delivered.dimensions(),
            expected,
            "setting must reach binary image presentation"
        );
        let coordinates = &response["result"]["structuredContent"]["observation"]["coordinates"];
        let mapping: waldo_protocol::CoordinateMapping =
            serde_json::from_value(coordinates.clone()).unwrap();
        let image_centre = LogicalPoint {
            x: f64::from(delivered.width()) / 2.0,
            y: f64::from(delivered.height()) / 2.0,
        };
        let logical_centre = LogicalPoint {
            x: mapping.logical_bounds.origin.x
                + image_centre.x * mapping.logical_bounds.width
                    / f64::from(mapping.model_image_pixels.width),
            y: mapping.logical_bounds.origin.y
                + image_centre.y * mapping.logical_bounds.height
                    / f64::from(mapping.model_image_pixels.height),
        };
        assert_eq!(
            logical_centre,
            LogicalPoint {
                x: 1280.0,
                y: 720.0
            },
            "delivered image centre must map to the logical capture centre"
        );
        assert_eq!(
            coordinates["source_pixels"],
            json!({"width":2560,"height":1440})
        );
        assert_eq!(
            coordinates["model_image_pixels"],
            json!({"width":expected.0,"height":expected.1})
        );
        drop(writer);
        assert!(child.wait().await.unwrap().success());
    }
    shutdown_tx.send(()).unwrap();
    service_task.await.unwrap().unwrap();
    fs::remove_dir_all(directory).unwrap();
}

async fn start_test_mcp(
    path: PathBuf,
) -> (
    tokio::io::DuplexStream,
    tokio::io::Lines<BufReader<tokio::io::DuplexStream>>,
    tokio::task::JoinHandle<Result<(), waldo_mcp::McpError>>,
) {
    let (mut writer, server_reader) = tokio::io::duplex(64 * 1024);
    let (server_writer, reader) = tokio::io::duplex(512 * 1024);
    let server = McpServer::new(path);
    let task = tokio::spawn(async move { server.run(server_reader, server_writer).await });
    let mut reader = BufReader::new(reader).lines();
    tokio::time::timeout(
        Duration::from_secs(30),
        open_session(&mut writer, &mut reader),
    )
    .await
    .unwrap();
    send(
        &mut writer,
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
    )
    .await;
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(30), receive(&mut reader))
            .await
            .unwrap()["result"]["tools"]
            .as_array()
            .unwrap()
            .len(),
        5
    );
    (writer, reader, task)
}

fn act_call() -> Value {
    json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{
        "name":"act","arguments":{"observation_id":1,"actions":[{"type":"key_chord","keys":["Return"]}],"verification":[]}
    }})
}

/// Accepts the server's next connection and completes its handshake.
async fn accept_connection(
    listener: &tokio::net::UnixListener,
    connection: u64,
) -> tokio::net::UnixStream {
    let (mut stream, _) = listener.accept().await.unwrap();
    let hello: waldo_protocol::ClientMessage =
        waldo_socket::read_message(&mut stream).await.unwrap();
    waldo_socket::write_message(
        &mut stream,
        &waldo_protocol::ServerMessage::Connected {
            request_id: hello.request_id(),
            connection_id: waldo_protocol::ConnectionId::new(connection),
            capabilities: waldo_protocol::Capabilities::unavailable(),
            live_desktop: None,
        },
    )
    .await
    .unwrap();
    stream
}

#[tokio::test]
async fn stdio_lost_act_reply_requires_observation_before_replay() {
    let path = test_socket();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    let peer = tokio::spawn(async move {
        let mut stream = accept_connection(&listener, 1).await;
        // Consume the first Act, then lose its reply before accepting a
        // new connection. The second Act must reach that new connection.
        let first = waldo_socket::read_message::<_, waldo_protocol::ClientMessage>(&mut stream)
            .await
            .unwrap();
        drop(stream);
        let mut stream = accept_connection(&listener, 2).await;
        let second = waldo_socket::read_message::<_, waldo_protocol::ClientMessage>(&mut stream)
            .await
            .unwrap();
        if let Reply::Answer(answer) = scripted_stop_answer(&second) {
            waldo_socket::write_message(&mut stream, &*answer)
                .await
                .unwrap();
        }
        (first, second)
    });
    let (mut writer, mut reader, task) = start_test_mcp(path.clone()).await;
    send(&mut writer, act_call()).await;
    let response = tokio::time::timeout(Duration::from_secs(30), receive(&mut reader))
        .await
        .unwrap();
    send(&mut writer, act_pressing(4, "b")).await;
    let resumed = receive_within(&mut reader).await;
    assert_eq!(resumed["id"], 4);
    assert_eq!(
        resumed["result"]["structuredContent"]["error"]["message"],
        "scripted answer"
    );
    let (first, second) = peer.await.unwrap();
    assert_eq!(sent_order(&[first, second]), ["Return", "b"]);
    drop(writer);
    task.await.unwrap().unwrap();
    fs::remove_dir_all(path.parent().unwrap()).unwrap();
    let result = &response["result"];
    assert_eq!(result["isError"], true);
    let error = &result["structuredContent"]["error"];
    assert_eq!(error["retryable"], false, "{response}");
    let message = error["message"].as_str().unwrap();
    assert!(message.contains("may have run"), "{message}");
    assert!(message.contains("Observe before you decide"), "{message}");
}

#[tokio::test]
async fn stdio_act_that_never_connected_remains_retryable() {
    let path = test_socket();
    let (mut writer, mut reader, task) = start_test_mcp(path).await;
    send(&mut writer, act_call()).await;
    let response = tokio::time::timeout(Duration::from_secs(30), receive(&mut reader))
        .await
        .unwrap();
    drop(writer);
    task.await.unwrap().unwrap();
    assert_eq!(response["result"]["isError"], true);
    assert_eq!(
        response["result"]["structuredContent"]["error"]["retryable"],
        true
    );
    assert!(!response.to_string().contains("may have run"));
}

struct UnrestoredExecutor;
impl ActionExecutor for UnrestoredExecutor {
    fn execute(
        &self,
        _action: &Action,
        _cancellation: &ExecutionToken,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        Ok(waldo_protocol::ActionRoute::VirtualKeyboard.into())
    }
    fn supports(&self, route: waldo_protocol::ActionRoute) -> bool {
        route == waldo_protocol::ActionRoute::VirtualKeyboard
    }
    fn release_all(&self) -> Option<String> {
        Some("clipboard restoration failed".into())
    }
}

/// Cannot put the clipboard back, and takes a while to find out.
struct SlowlyUnrestoredExecutor(mpsc::Sender<()>);
impl ActionExecutor for SlowlyUnrestoredExecutor {
    fn execute(
        &self,
        action: &Action,
        cancellation: &ExecutionToken,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        UnrestoredExecutor.execute(action, cancellation)
    }
    fn supports(&self, route: waldo_protocol::ActionRoute) -> bool {
        UnrestoredExecutor.supports(route)
    }
    fn release_all(&self) -> Option<String> {
        let _ = self.0.send(());
        std::thread::sleep(Duration::from_millis(500));
        UnrestoredExecutor.release_all()
    }
}

// The clean-up holds the thread it runs on.
#[tokio::test(flavor = "multi_thread")]
async fn the_next_result_says_what_a_cancelled_stop_left() {
    let path = test_socket();
    let (releasing_tx, releasing_rx) = mpsc::channel();
    let service = ControllerService::bind_with_all_backends(
        &path,
        Duration::from_secs(30),
        Arc::new(FixedInspector),
        Arc::new(FixedCapturer),
        Arc::new(SlowlyUnrestoredExecutor(releasing_tx)),
    )
    .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let service_task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let (mut writer, mut reader, mcp_task) = start_test_mcp(path.clone()).await;
    send(&mut writer, json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{
        "name":"observe","arguments":{"source":{"type":"output","output_id":"DP-1"},"include_accessibility":false,"desktop":{"type":"live"}}
    }}))
    .await;
    let observed = receive_within(&mut reader).await;
    let observation_id = observed["result"]["structuredContent"]["observation"]["id"].clone();
    send(&mut writer, json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{
        "name":"act","arguments":{"observation_id":observation_id,"actions":[{"type":"key_chord","keys":["Return"]}],"verification":[]}
    }}))
    .await;
    assert_eq!(receive_within(&mut reader).await["id"], 3);

    send(&mut writer, stop_call(4)).await;
    tokio::task::spawn_blocking(move || releasing_rx.recv_timeout(Duration::from_secs(30)))
        .await
        .unwrap()
        .unwrap();
    send(
        &mut writer,
        json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":4}}),
    )
    .await;

    // The controller answers the Stop before it reads the Query.
    let query = |id: u64| {
        json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{
            "name":"query","arguments":{"include_windows":false,"desktop":{"type":"live"}}
        }})
    };
    send(&mut writer, query(5)).await;
    let next = receive_within(&mut reader).await;
    assert_eq!(next["id"], 5, "the cancelled stop was answered: {next}");
    let told = &next["result"]["structuredContent"]["cancelled_stops"];
    assert_eq!(told.as_array().map(Vec::len), Some(1), "{next}");
    assert_eq!(
        told[0]["cleanup_limitation"],
        "clipboard restoration failed"
    );
    assert!(
        told[0]["message"]
            .as_str()
            .unwrap()
            .contains("took effect all the same")
    );
    send(&mut writer, query(6)).await;
    let after = receive_within(&mut reader).await;
    assert!(after["result"]["structuredContent"]["cancelled_stops"].is_null());

    drop(writer);
    mcp_task.await.unwrap().unwrap();
    shutdown_tx.send(()).unwrap();
    service_task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn stdio_stop_with_failed_cleanup_retains_release_and_reports_error() {
    let path = test_socket();
    let service = ControllerService::bind_with_all_backends(
        &path,
        Duration::from_secs(30),
        Arc::new(FixedInspector),
        Arc::new(FixedCapturer),
        Arc::new(UnrestoredExecutor),
    )
    .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let service_task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let (mut writer, mut reader, task) = start_test_mcp(path.clone()).await;
    send(&mut writer, json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{
        "name":"observe","arguments":{"source":{"type":"output","output_id":"DP-1"},"include_accessibility":false,"desktop":{"type":"live"}}
    }})).await;
    let observed = tokio::time::timeout(Duration::from_secs(30), receive(&mut reader))
        .await
        .unwrap();
    let mut act = act_call();
    act["params"]["arguments"]["observation_id"] =
        observed["result"]["structuredContent"]["observation"]["id"].clone();
    send(&mut writer, act).await;
    let acted = tokio::time::timeout(Duration::from_secs(30), receive(&mut reader))
        .await
        .unwrap();
    let session = acted["result"]["structuredContent"]["result"]["driving_session"].clone();
    assert!(session.is_number(), "{acted}");
    send(&mut writer, json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"stop","arguments":{}}})).await;
    let stopped = tokio::time::timeout(Duration::from_secs(30), receive(&mut reader))
        .await
        .unwrap();
    drop(writer);
    task.await.unwrap().unwrap();
    shutdown_tx.send(()).unwrap();
    service_task.await.unwrap().unwrap();
    fs::remove_dir_all(path.parent().unwrap()).unwrap();
    assert_eq!(
        stopped["result"]["structuredContent"]["result"]["released_sessions"][0]["driving_session"],
        session
    );
    assert_eq!(
        stopped["result"]["structuredContent"]["result"]["cleanup_limitation"],
        "clipboard restoration failed"
    );
    assert_eq!(stopped["result"]["isError"], true, "{stopped}");
}

#[tokio::test]
async fn stdio_decode_errors_do_not_repeat_client_values() {
    let (mut writer, mut reader, task) = start_test_mcp(test_socket()).await;
    for arguments in [
        json!({"observation_id":"secret\"escaped secret","actions":[],"verification":[]}),
        json!({"observation_id":1,"actions":[{"type":"secret`variant"}],"verification":[]}),
        json!({"observation_id":1,"actions":[],"verification":[],"secret`field":true}),
    ] {
        send(&mut writer, json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"act","arguments":arguments}})).await;
        let response = tokio::time::timeout(Duration::from_secs(30), receive(&mut reader))
            .await
            .unwrap();
        assert_eq!(response["result"]["isError"], true);
        assert!(!response.to_string().contains("secret"), "{response}");
    }
    drop(writer);
    task.await.unwrap().unwrap();
}

/// Hands out private desktops that run nothing, each with the fixed
/// output and frame, and input that works.
struct FakeDesktops;

impl waldo_service::PrivateDesktopHost for FakeDesktops {
    fn capability(&self) -> waldo_protocol::BackendCapability {
        waldo_protocol::BackendCapability {
            available: true,
            version: None,
            limitation: None,
        }
    }

    fn stand_up(&self) -> Result<waldo_service::StoodUpDesktop, ProtocolError> {
        Ok(waldo_service::StoodUpDesktop {
            backends: WatchedDesktop::default().backends(),
            running: Box::new(NothingRunning),
        })
    }
}

struct NothingRunning;

impl waldo_service::RunningPrivateDesktop for NothingRunning {
    fn launch_environment(&self) -> waldo_protocol::LaunchEnvironment {
        waldo_protocol::LaunchEnvironment::default()
    }

    fn adopt_launched(&self, _process: u32) -> std::io::Result<()> {
        Ok(())
    }

    fn end(self: Box<Self>) -> Option<String> {
        None
    }
}

fn fixed_backends() -> waldo_service::DesktopBackends {
    waldo_service::DesktopBackends {
        inspector: Arc::new(FixedInspector),
        capturer: Arc::new(FixedCapturer),
        accessibility: None,
        accessibility_failure: None,
        executor: Arc::new(waldo_action::UnavailableActionExecutor),
    }
}

#[tokio::test]
async fn an_mcp_session_naming_no_desktop_works_on_one_private_desktop_of_its_own() {
    let path = test_socket();
    let service = ControllerService::bind_with_desktops(
        &path,
        Duration::from_secs(30),
        fixed_backends(),
        Arc::new(FakeDesktops),
    )
    .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let service_task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let (mut writer, mut reader, task) = start_test_mcp(path.clone()).await;

    send(
        &mut writer,
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{
            "name":"query","arguments":{"include_windows":false}
        }}),
    )
    .await;
    let queried = tokio::time::timeout(Duration::from_secs(30), receive(&mut reader))
        .await
        .unwrap();
    let result = &queried["result"]["structuredContent"]["result"];
    let desktop_id = result["desktop_id"].clone();
    let own = result["desktops"]
        .as_array()
        .unwrap()
        .iter()
        .find(|desktop| desktop["id"] == desktop_id)
        .unwrap();
    assert_eq!(own["kind"], "private", "{queried}");

    send(&mut writer, json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{
        "name":"observe","arguments":{"source":{"type":"output","output_id":"DP-1"},"include_accessibility":false}
    }}))
    .await;
    let observed = tokio::time::timeout(Duration::from_secs(30), receive(&mut reader))
        .await
        .unwrap();
    assert_eq!(
        observed["result"]["structuredContent"]["observation"]["desktop_id"], desktop_id,
        "{observed}"
    );

    drop(writer);
    task.await.unwrap().unwrap();
    shutdown_tx.send(()).unwrap();
    service_task.await.unwrap().unwrap();
    fs::remove_dir_all(path.parent().unwrap()).unwrap();
}

/// Stands up a controller whose one action blocks until it is cancelled,
/// opens an MCP session on it, and starts an Act that the controller is
/// running when this returns.
async fn running_act() -> RunningAct {
    let path = test_socket();
    let (started_tx, started_rx) = mpsc::channel();
    let finished = Arc::new(AtomicBool::new(false));
    let service = ControllerService::bind_with_all_backends(
        &path,
        Duration::from_secs(30),
        Arc::new(FixedInspector),
        Arc::new(FixedCapturer),
        Arc::new(BlockingExecutor {
            started: started_tx,
            finished: Arc::clone(&finished),
        }),
    )
    .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let service_task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let (mut writer, mut reader, mcp_task) = start_test_mcp(path.clone()).await;

    send(&mut writer, json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{
        "name":"observe","arguments":{"source":{"type":"output","output_id":"DP-1"},"include_accessibility":false,"desktop":{"type":"live"}}
    }}))
    .await;
    let observed = receive(&mut reader).await;
    let observation_id = observed["result"]["structuredContent"]["observation"]["id"].clone();
    send(&mut writer, json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{
        "name":"act","arguments":{"observation_id":observation_id,"actions":[{"type":"key_chord","keys":["Return"]}],"verification":[]}
    }}))
    .await;
    let started = tokio::task::spawn_blocking(move || {
        started_rx.recv_timeout(Duration::from_secs(30)).unwrap();
        started_rx
    })
    .await
    .unwrap();
    RunningAct {
        path,
        observation_id,
        started,
        finished,
        writer,
        reader,
        mcp_task,
        shutdown_tx,
        service_task,
    }
}

struct RunningAct {
    path: PathBuf,
    /// The observation the running Act was grounded on.
    observation_id: Value,
    /// Signalled each time the controller begins an action.
    started: mpsc::Receiver<()>,
    finished: Arc<AtomicBool>,
    writer: tokio::io::DuplexStream,
    reader: tokio::io::Lines<BufReader<tokio::io::DuplexStream>>,
    mcp_task: tokio::task::JoinHandle<Result<(), waldo_mcp::McpError>>,
    shutdown_tx: oneshot::Sender<()>,
    service_task: tokio::task::JoinHandle<Result<(), waldo_service::ServiceError>>,
}

async fn wait_until(flag: &AtomicBool) {
    tokio::time::timeout(Duration::from_secs(30), async {
        while !flag.load(Ordering::Acquire) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the controller cancelled the running batch");
}

#[tokio::test]
async fn a_cancelled_act_is_stopped_at_the_controller_and_never_answered() {
    let RunningAct {
        path,
        finished,
        mut writer,
        mut reader,
        mcp_task,
        shutdown_tx,
        service_task,
        ..
    } = running_act().await;

    send(
        &mut writer,
        json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":3,"reason":"operator changed their mind"}}),
    )
    .await;
    wait_until(&finished).await;

    send(
        &mut writer,
        json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{
            "name":"query","arguments":{"include_windows":false,"desktop":{"type":"live"}}
        }}),
    )
    .await;
    let next = tokio::time::timeout(Duration::from_secs(30), receive(&mut reader))
        .await
        .unwrap();
    assert_eq!(
        next["id"], 4,
        "the cancelled Act must not be answered: {next}"
    );
    assert_eq!(
        next["result"]["structuredContent"]["result"]["driving_session"],
        Value::Null,
        "the cancellation released the driving lease as Stop does: {next}"
    );
    let told = &next["result"]["structuredContent"]["cancelled_acts"];
    assert_eq!(told.as_array().map(Vec::len), Some(1), "{next}");
    let message = told[0]["message"].as_str().unwrap();
    assert!(
        message.contains("was cancelled before it was answered")
            && message.contains("let go of every desktop"),
        "{message}"
    );
    assert_eq!(
        told[0]["receipts"][0]["error"]["code"], "cancelled",
        "the receipts say how far the Act got: {next}"
    );

    send(
        &mut writer,
        json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{
            "name":"query","arguments":{"include_windows":false,"desktop":{"type":"live"}}
        }}),
    )
    .await;
    let after = receive(&mut reader).await;
    assert!(
        after["result"]["structuredContent"]["cancelled_acts"].is_null(),
        "a cancelled Act is told of once: {after}"
    );

    drop(writer);
    mcp_task.await.unwrap().unwrap();
    assert!(reader.next_line().await.unwrap().is_none());
    shutdown_tx.send(()).unwrap();
    service_task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn an_act_cancelled_while_another_runs_never_runs_and_leaves_the_other_running() {
    let RunningAct {
        path,
        observation_id,
        started,
        finished,
        mut writer,
        mut reader,
        mcp_task,
        shutdown_tx,
        service_task,
    } = running_act().await;

    send(&mut writer, json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{
        "name":"act","arguments":{"observation_id":observation_id,"actions":[{"type":"key_chord","keys":["Return"]}],"verification":[]}
    }}))
    .await;
    send(
        &mut writer,
        json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":4}}),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        !finished.load(Ordering::Acquire),
        "cancelling the waiting Act stopped the running one"
    );

    send(
        &mut writer,
        json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":3}}),
    )
    .await;
    wait_until(&finished).await;
    let started_again =
        tokio::task::spawn_blocking(move || started.recv_timeout(Duration::from_millis(500)))
            .await
            .unwrap();
    assert!(
        started_again.is_err(),
        "the cancelled Act reached the controller and ran"
    );

    send(
        &mut writer,
        json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{
            "name":"query","arguments":{"include_windows":false,"desktop":{"type":"live"}}
        }}),
    )
    .await;
    let next = tokio::time::timeout(Duration::from_secs(30), receive(&mut reader))
        .await
        .unwrap();
    assert_eq!(next["id"], 5, "a cancelled Act was answered: {next}");

    drop(writer);
    mcp_task.await.unwrap().unwrap();
    assert!(reader.next_line().await.unwrap().is_none());
    shutdown_tx.send(()).unwrap();
    service_task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn closing_stdin_ends_a_running_act_and_answers_nothing_more() {
    let RunningAct {
        path,
        finished,
        writer,
        mut reader,
        mcp_task,
        shutdown_tx,
        service_task,
        ..
    } = running_act().await;

    drop(writer);
    tokio::time::timeout(Duration::from_secs(30), mcp_task)
        .await
        .expect("the server exits once stdin closes")
        .unwrap()
        .unwrap();
    wait_until(&finished).await;
    assert!(
        reader.next_line().await.unwrap().is_none(),
        "nothing is written after stdin closes"
    );

    shutdown_tx.send(()).unwrap();
    service_task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn a_2026_07_28_client_drives_every_tool_without_a_handshake() {
    let path = test_socket();
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let service = ControllerService::bind_with_all_backends(
        &path,
        Duration::from_secs(30),
        Arc::new(FixedInspector),
        Arc::new(FixedCapturer),
        Arc::new(RecordingExecutor {
            actions: Arc::clone(&recorded),
        }),
    )
    .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let service_task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let (mut writer, server_reader) = tokio::io::duplex(64 * 1024);
    let (server_writer, reader) = tokio::io::duplex(512 * 1024);
    let server = McpServer::new(path.clone());
    let mcp_task = tokio::spawn(async move { server.run(server_reader, server_writer).await });
    let mut reader = BufReader::new(reader).lines();
    let meta = json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientCapabilities": {},
        "io.modelcontextprotocol/clientInfo": {"name": "waldo-test", "version": "1"}
    });
    let mut call = async |id: u64, name: &str, arguments: Value| {
        send(
            &mut writer,
            json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{
                "_meta": meta, "name": name, "arguments": arguments
            }}),
        )
        .await;
        let response = tokio::time::timeout(Duration::from_secs(30), receive(&mut reader))
            .await
            .unwrap();
        assert_eq!(response["id"], id);
        assert_eq!(response["result"]["resultType"], "complete", "{response}");
        assert_eq!(
            response["result"]["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
            "waldo"
        );
        assert_ne!(response["result"]["isError"], true, "{response}");
        response["result"].clone()
    };

    let permitted = call(9, "permission", told_it_may("live_desktop", "once")).await;
    assert_eq!(
        permitted["structuredContent"],
        json!({
            "type": "permission",
            "live_desktop": "once",
            "accounts": "ask",
            "outcome": "permitted",
            "asked_now": false
        })
    );
    let queried = call(
        1,
        "query",
        json!({"include_windows": false, "desktop": {"type": "live"}}),
    )
    .await;
    assert_eq!(queried["structuredContent"]["type"], "queried");
    let observed = call(
        2,
        "observe",
        json!({"source": {"type": "output", "output_id": "DP-1"}, "include_accessibility": false, "desktop": {"type": "live"}}),
    )
    .await;
    assert_eq!(observed["content"][1]["type"], "image");
    let observation_id = observed["structuredContent"]["observation"]["id"].clone();
    let acted = call(
        3,
        "act",
        json!({
            "observation_id": observation_id,
            "actions": [{"type": "pointer_click", "position": {"x": 960, "y": 540}, "button": "primary", "count": 1}],
            "verification": []
        }),
    )
    .await;
    assert_eq!(
        acted["structuredContent"]["result"]["stop_reason"],
        "completed"
    );
    assert_eq!(acted["content"][1]["type"], "image");
    let stopped = call(4, "stop", json!({})).await;
    assert_eq!(stopped["structuredContent"]["type"], "stopped");
    assert_eq!(recorded.lock().unwrap().len(), 1);

    drop(writer);
    mcp_task.await.unwrap().unwrap();
    shutdown_tx.send(()).unwrap();
    service_task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn closing_stdin_ends_a_running_act_while_stdout_is_not_read() {
    let RunningAct {
        path,
        finished,
        mut writer,
        reader,
        mcp_task,
        shutdown_tx,
        service_task,
        ..
    } = running_act().await;

    // Far more listings than the unread output pipe holds, so the server's
    // writes block for as long as nobody reads.
    for id in 100..400 {
        send(
            &mut writer,
            json!({"jsonrpc":"2.0","id":id,"method":"tools/list"}),
        )
        .await;
    }
    drop(writer);
    wait_until(&finished).await;
    tokio::time::timeout(Duration::from_secs(30), mcp_task)
        .await
        .expect("the server exits though its output is never read")
        .unwrap()
        .unwrap();

    drop(reader);
    shutdown_tx.send(()).unwrap();
    service_task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

/// A 2026-07-28 `tools/call`, which carries its revision and needs no
/// handshake.
fn modern_call(id: u64, name: &str, arguments: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{
        "_meta": {
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientCapabilities": {}
        },
        "name": name,
        "arguments": arguments
    }})
}

fn private_desktop_ids(result: &Value) -> Vec<Value> {
    result["structuredContent"]["result"]["desktops"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|desktop| desktop["kind"] == "private")
        .map(|desktop| desktop["id"].clone())
        .collect()
}

#[tokio::test]
async fn under_2026_07_28_each_private_request_starts_a_desktop_named_by_its_id_afterwards() {
    let path = test_socket();
    let service = ControllerService::bind_with_desktops(
        &path,
        Duration::from_secs(30),
        fixed_backends(),
        Arc::new(FakeDesktops),
    )
    .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let service_task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let (mut writer, server_reader) = tokio::io::duplex(64 * 1024);
    let (server_writer, reader) = tokio::io::duplex(512 * 1024);
    let server = McpServer::new(path.clone());
    let mcp_task = tokio::spawn(async move { server.run(server_reader, server_writer).await });
    let mut reader = BufReader::new(reader).lines();
    let mut call = async |id: u64, name: &str, arguments: Value| {
        send(&mut writer, modern_call(id, name, arguments)).await;
        let response = tokio::time::timeout(Duration::from_secs(30), receive(&mut reader))
            .await
            .unwrap();
        assert_eq!(response["id"], id);
        response["result"].clone()
    };

    let first = call(
        1,
        "query",
        json!({"include_windows": false, "desktop": {"type": "private"}}),
    )
    .await;
    let second = call(2, "query", json!({"include_windows": false})).await;
    let first_id = first["structuredContent"]["result"]["desktop_id"].clone();
    let second_id = second["structuredContent"]["result"]["desktop_id"].clone();
    assert!(first_id.is_string(), "{first}");
    assert_ne!(first_id, second_id, "each request is a caller of its own");
    assert_eq!(private_desktop_ids(&second), [first_id.clone(), second_id]);

    // Named by its identifier, in whatever letter case, the first desktop
    // is found again.
    let typed = first_id.as_str().unwrap().to_uppercase();
    let observed = call(
        3,
        "observe",
        json!({"source": {"type": "output", "output_id": "DP-1"}, "include_accessibility": false, "desktop": {"type": "existing", "desktop_id": typed}}),
    )
    .await;
    assert_eq!(
        observed["structuredContent"]["observation"]["desktop_id"],
        first_id
    );

    // A request that fails on the desktop stood up for it leaves none behind.
    let failed = call(
        4,
        "observe",
        json!({"source": {"type": "output", "output_id": "MISSING"}, "include_accessibility": false, "desktop": {"type": "private"}}),
    )
    .await;
    assert_eq!(failed["isError"], true, "{failed}");
    let after = call(
        5,
        "query",
        json!({"include_windows": false, "desktop": {"type": "existing", "desktop_id": first_id}}),
    )
    .await;
    assert_eq!(private_desktop_ids(&after), private_desktop_ids(&second));

    drop(writer);
    mcp_task.await.unwrap().unwrap();
    shutdown_tx.send(()).unwrap();
    service_task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

/// The server names the desktop it stands up for such a request, and the
/// controller calls a named desktop that ended over for good.
#[tokio::test]
async fn under_2026_07_28_a_request_whose_new_desktop_ends_under_it_is_told_to_ask_again() {
    use waldo_protocol::{ClientMessage, ErrorCode, ServerMessage};
    let mut controller = ScriptedController::start(|message| {
        let desktop_id = waldo_protocol::DesktopId::from_index(1).unwrap();
        Reply::Answer(Box::new(match message {
            ClientMessage::StartDesktop { request_id } => ServerMessage::DesktopStarted {
                request_id: *request_id,
                result: waldo_protocol::StartDesktopResult { desktop_id },
            },
            other => ServerMessage::Error {
                request_id: Some(other.request_id()),
                error: ProtocolError {
                    code: ErrorCode::UnknownDesktop,
                    message: "its compositor stopped running".into(),
                    retryable: false,
                },
            },
        }))
    });
    let (mut writer, server_reader) = tokio::io::duplex(64 * 1024);
    let (server_writer, reader) = tokio::io::duplex(512 * 1024);
    let server = McpServer::new(controller.path.clone());
    let mcp_task = tokio::spawn(async move { server.run(server_reader, server_writer).await });
    let mut reader = BufReader::new(reader).lines();

    // This controller does not say which desktop is the live one, so one named
    // needs a yes.
    let yes = told_it_may("live_desktop", "once");
    send(&mut writer, modern_call(90, "permission", yes)).await;
    assert_eq!(receive_within(&mut reader).await["id"], 90);
    let source = json!({"type": "output", "output_id": "DP-1"});
    let existing = json!({
        "type": "existing",
        "desktop_id": waldo_protocol::DesktopId::from_index(1).unwrap()
    });
    let calls = [
        (
            "query",
            json!({"include_windows": false, "desktop": {"type": "private"}}),
            true,
        ),
        ("query", json!({"include_windows": false}), true),
        (
            "observe",
            json!({"source": source, "include_accessibility": false, "desktop": {"type": "private"}}),
            true,
        ),
        (
            "query",
            json!({"include_windows": false, "desktop": existing}),
            false,
        ),
    ];
    for (id, (name, arguments, retryable)) in (1..).zip(calls) {
        send(&mut writer, modern_call(id, name, arguments.clone())).await;
        let answer = receive_within(&mut reader).await;
        let error = &answer["result"]["structuredContent"]["error"];
        assert_eq!(error["code"], "unknown_desktop", "{answer}");
        assert_eq!(
            error["retryable"], retryable,
            "{name} {arguments}: {answer}"
        );
    }
    // Each of the first three is a start, the request and the desktop's end.
    assert_eq!(controller.received(10).await.len(), 10);

    drop(writer);
    mcp_task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(controller.path.parent().unwrap());
}

/// Private desktops whose start waits until the test lets it finish, so a
/// request can be cancelled while its desktop starts.
struct HeldDesktops {
    starting: Mutex<mpsc::Sender<()>>,
    finish: Mutex<mpsc::Receiver<()>>,
}

impl waldo_service::PrivateDesktopHost for HeldDesktops {
    fn capability(&self) -> waldo_protocol::BackendCapability {
        FakeDesktops.capability()
    }

    fn stand_up(&self) -> Result<waldo_service::StoodUpDesktop, ProtocolError> {
        self.starting.lock().unwrap().send(()).unwrap();
        self.finish
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(30))
            .unwrap();
        FakeDesktops.stand_up()
    }
}

#[tokio::test]
async fn under_2026_07_28_a_request_cancelled_while_its_desktop_starts_leaves_none_behind() {
    let path = test_socket();
    let (starting_tx, starting) = mpsc::channel();
    let (finish, finish_rx) = mpsc::channel();
    let service = ControllerService::bind_with_desktops(
        &path,
        Duration::from_secs(30),
        fixed_backends(),
        Arc::new(HeldDesktops {
            starting: Mutex::new(starting_tx),
            finish: Mutex::new(finish_rx),
        }),
    )
    .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let service_task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let (mut writer, server_reader) = tokio::io::duplex(64 * 1024);
    let (server_writer, reader) = tokio::io::duplex(512 * 1024);
    let server = McpServer::new(path.clone());
    let mcp_task = tokio::spawn(async move { server.run(server_reader, server_writer).await });
    let mut reader = BufReader::new(reader).lines();

    send(
        &mut writer,
        modern_call(
            1,
            "query",
            json!({"include_windows": false, "desktop": {"type": "private"}}),
        ),
    )
    .await;
    tokio::task::spawn_blocking(move || starting.recv_timeout(Duration::from_secs(30)).unwrap())
        .await
        .unwrap();
    send(
        &mut writer,
        json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}}),
    )
    .await;
    // Input is read in order, so the cancellation has been acted on once a
    // request sent after it is answered.
    send(
        &mut writer,
        json!({"jsonrpc":"2.0","id":"after","method":"tools/list","params":{"_meta": {
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientCapabilities": {}
        }}}),
    )
    .await;
    let listed = tokio::time::timeout(Duration::from_secs(30), receive(&mut reader))
        .await
        .unwrap();
    assert_eq!(listed["id"], "after", "{listed}");
    send(
        &mut writer,
        modern_call(90, "permission", told_it_may("live_desktop", "once")),
    )
    .await;
    assert_eq!(receive_within(&mut reader).await["id"], 90);
    finish.send(()).unwrap();
    let mut id = 2;
    let ended = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            send(
                &mut writer,
                modern_call(
                    id,
                    "query",
                    json!({"include_windows": false, "desktop": {"type": "live"}}),
                ),
            )
            .await;
            let response = receive(&mut reader).await;
            assert_eq!(
                response["id"], id,
                "the cancelled request was answered: {response}"
            );
            if private_desktop_ids(&response["result"]).is_empty() {
                break;
            }
            id += 1;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(
        ended.is_ok(),
        "the cancelled request's desktop was left running"
    );

    drop(writer);
    mcp_task.await.unwrap().unwrap();
    shutdown_tx.send(()).unwrap();
    service_task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn under_2026_07_28_each_observe_naming_private_or_no_desktop_starts_one_of_its_own() {
    let path = test_socket();
    let service = ControllerService::bind_with_desktops(
        &path,
        Duration::from_secs(30),
        fixed_backends(),
        Arc::new(FakeDesktops),
    )
    .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let service_task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let (mut writer, server_reader) = tokio::io::duplex(64 * 1024);
    let (server_writer, reader) = tokio::io::duplex(512 * 1024);
    let server = McpServer::new(path.clone());
    let mcp_task = tokio::spawn(async move { server.run(server_reader, server_writer).await });
    let mut reader = BufReader::new(reader).lines();
    let mut call = async |id: u64, name: &str, arguments: Value| {
        send(&mut writer, modern_call(id, name, arguments)).await;
        let response = tokio::time::timeout(Duration::from_secs(30), receive(&mut reader))
            .await
            .unwrap();
        assert_eq!(response["id"], id);
        assert_ne!(response["result"]["isError"], true, "{response}");
        response["result"].clone()
    };
    call(90, "permission", told_it_may("live_desktop", "once")).await;
    let source = json!({"type": "output", "output_id": "DP-1"});

    let named = call(
        1,
        "observe",
        json!({"source": source, "include_accessibility": false, "desktop": {"type": "private"}}),
    )
    .await;
    let unnamed = call(
        2,
        "observe",
        json!({"source": source, "include_accessibility": false}),
    )
    .await;
    let named_id = named["structuredContent"]["observation"]["desktop_id"].clone();
    let unnamed_id = unnamed["structuredContent"]["observation"]["desktop_id"].clone();
    assert!(named_id.is_string(), "{named}");
    assert!(unnamed_id.is_string(), "{unnamed}");
    assert_ne!(named_id, unnamed_id, "each observe is a caller of its own");

    let listed = call(
        3,
        "query",
        json!({"include_windows": false, "desktop": {"type": "live"}}),
    )
    .await;
    assert_eq!(private_desktop_ids(&listed), [named_id, unnamed_id]);

    drop(writer);
    mcp_task.await.unwrap().unwrap();
    shutdown_tx.send(()).unwrap();
    service_task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn a_stop_withdraws_every_act_read_before_it_that_had_not_reached_the_controller() {
    let RunningAct {
        path,
        observation_id,
        started,
        finished,
        mut writer,
        mut reader,
        mcp_task,
        shutdown_tx,
        service_task,
    } = running_act().await;

    for id in [4, 5] {
        send(&mut writer, json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{
            "name":"act","arguments":{"observation_id":observation_id,"actions":[{"type":"key_chord","keys":["Return"]}],"verification":[]}
        }}))
        .await;
    }
    send(
        &mut writer,
        json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"stop","arguments":{}}}),
    )
    .await;
    let mut answered = std::collections::BTreeMap::new();
    for _ in 0..4 {
        let response = tokio::time::timeout(Duration::from_secs(30), receive(&mut reader))
            .await
            .unwrap();
        answered.insert(response["id"].as_u64().unwrap(), response);
    }
    assert!(
        finished.load(Ordering::Acquire),
        "the running act was stopped"
    );
    assert_eq!(
        answered[&6]["result"]["structuredContent"]["type"], "stopped",
        "{}",
        answered[&6]
    );
    for id in [4, 5] {
        let withdrawn = &answered[&id]["result"];
        assert_eq!(withdrawn["isError"], true, "{withdrawn}");
        assert_eq!(
            withdrawn["structuredContent"]["error"]["code"], "cancelled",
            "{withdrawn}"
        );
        let message = withdrawn["structuredContent"]["error"]["message"]
            .as_str()
            .unwrap();
        assert!(message.contains("a stop sent after this act"), "{message}");
        assert!(message.contains("none of its actions ran"), "{message}");
        assert_eq!(
            withdrawn["structuredContent"]["error"]["retryable"], false,
            "{withdrawn}"
        );
    }
    assert!(
        started.try_recv().is_err(),
        "an act read before the stop reached the controller"
    );

    drop(writer);
    mcp_task.await.unwrap().unwrap();
    shutdown_tx.send(()).unwrap();
    service_task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

// Several worker threads, so tasks spawned in line order can start in another.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn acts_reach_the_controller_in_the_order_their_lines_arrived() {
    let path = test_socket();
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let service = ControllerService::bind_with_all_backends(
        &path,
        Duration::from_secs(30),
        Arc::new(FixedInspector),
        Arc::new(FixedCapturer),
        Arc::new(RecordingExecutor {
            actions: Arc::clone(&recorded),
        }),
    )
    .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let service_task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let (mut writer, mut reader, mcp_task) = start_test_mcp(path.clone()).await;

    send(&mut writer, json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{
        "name":"observe","arguments":{"source":{"type":"output","output_id":"DP-1"},"include_accessibility":false,"desktop":{"type":"live"}}
    }}))
    .await;
    let observed = receive(&mut reader).await;
    let observation_id = observed["result"]["structuredContent"]["observation"]["id"].clone();

    // Fewer than the observations the controller retains, so all may cite one.
    let xs: Vec<f64> = (0..5).map(|step| f64::from(100 + step * 10)).collect();
    for (id, x) in (10_u64..).zip(&xs) {
        send(
            &mut writer,
            json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{
                "name":"act","arguments":{"observation_id":observation_id,"actions":[
                    {"type":"pointer_click","position":{"x":x,"y":100},"button":"primary","count":1}
                ],"verification":[]}
            }}),
        )
        .await;
    }
    for _ in &xs {
        let response = tokio::time::timeout(Duration::from_secs(30), receive(&mut reader))
            .await
            .unwrap();
        assert_ne!(response["result"]["isError"], true, "{response}");
    }

    let clicked: Vec<f64> = recorded
        .lock()
        .unwrap()
        .iter()
        .map(|action| match action {
            Action::PointerClick { position, .. } => position.x,
            other => panic!("unexpected action {other:?}"),
        })
        .collect();
    assert_eq!(clicked, xs);

    drop(writer);
    mcp_task.await.unwrap().unwrap();
    shutdown_tx.send(()).unwrap();
    service_task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn an_act_cancelled_before_it_is_sent_never_reaches_the_controller() {
    let mut controller = ScriptedController::start(scripted_stop_answer);
    let (mut writer, mut reader, mcp_task) = start_test_mcp(controller.path.clone()).await;

    // One write, so the cancellation is read before the Act's task first
    // runs, and the query after both shows the cancellation was acted on.
    let act = act_pressing(4, "a");
    let cancelled =
        json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":4}});
    let query = json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{
        "name":"query","arguments":{"include_windows":false,"desktop":{"type":"live"}}
    }});
    writer
        .write_all(format!("{act}\n{cancelled}\n{query}\n").as_bytes())
        .await
        .unwrap();
    let next = receive_within(&mut reader).await;
    assert_eq!(next["id"], 5, "the cancelled act was answered: {next}");

    drop(writer);
    mcp_task.await.unwrap().unwrap();
    assert!(reader.next_line().await.unwrap().is_none());
    let received = controller.received(1).await;
    assert!(
        matches!(received[..], [waldo_protocol::ClientMessage::Query { .. }]),
        "the cancelled act reached the controller: {received:?}"
    );
    let _ = fs::remove_dir_all(controller.path.parent().unwrap());
}

/// An observation of a full screen of fine grain, which takes far longer to
/// encode for the model than a message takes to arrive.
fn slow_observation() -> Value {
    let png = encoded_image(1920, 1080, |x, y| {
        let mixed = (x + y * 1920).wrapping_mul(2_654_435_761);
        let grain = (mixed ^ (mixed >> 15)).wrapping_mul(2_246_822_519);
        let shade = if grain >> 31 == 0 { 0 } else { 255 };
        Rgba([shade, shade, shade, 255])
    });
    let pixels = json!({"width": 1920, "height": 1080});
    json!({
                    "id": 7,
                    "desktop_id": "rampant-badger",
                    "captured_at_unix_ms": 1,
                    "source": {"type": "output", "output_id": "fixture"},
                    "stable_output_id": "fixture",
                    "capture": {"route": "full_output", "output_local_bounds": null},
                    "image": {"mime_type": "image/png", "data_base64": BASE64.encode(png)},
                    "coordinates": {
                        "source_pixels": pixels,
                        "model_image_pixels": pixels,
                        "logical_bounds": {
                            "origin": {"x": 0.0, "y": 0.0}, "width": 1920.0, "height": 1080.0
                        },
                        "scale": 1.0,
                        "transform": "normal"
                    },
                    "focus": {"window_id": null, "element": null},
                    "accessibility": [],
                    "accessibility_available": false
    })
}

/// A completed Act whose result shows [`slow_observation`].
fn acted_with_a_slow_picture(request_id: waldo_protocol::RequestId) -> Reply {
    Reply::Answer(Box::new(
        serde_json::from_value(json!({
            "type": "acted",
            "request_id": request_id,
            "result": {
                "driving_session": 1,
                "receipts": [],
                "first_not_executed": null,
                "stop_reason": "completed",
                "previous_lease_limitation": "a key may still be held",
                "observation": slow_observation(),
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
        .unwrap(),
    ))
}

#[tokio::test]
async fn an_act_cancelled_while_its_picture_is_encoded_is_stopped_and_never_answered() {
    let mut controller = ScriptedController::start(|message| match message {
        waldo_protocol::ClientMessage::Act { request_id, .. } => {
            acted_with_a_slow_picture(*request_id)
        }
        other => scripted_stop_answer(other),
    });
    let (mut writer, mut reader, mcp_task) = start_test_mcp(controller.path.clone()).await;

    send(&mut writer, act_pressing(3, "a")).await;
    controller.received(1).await;
    // Long enough for the controller's answer to arrive, and short beside
    // the encoding of its picture.
    tokio::time::sleep(Duration::from_millis(100)).await;
    send(
        &mut writer,
        json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":3}}),
    )
    .await;

    assert_eq!(sent_order(&controller.received(2).await), ["a", "stop"]);
    send(&mut writer, stop_call(4)).await;
    let next = receive_within(&mut reader).await;
    assert_eq!(next["id"], 4, "the cancelled act was answered");
    assert_eq!(
        next["result"]["structuredContent"]["cancelled_acts"][0]["previous_lease_limitation"],
        "a key may still be held",
        "what the act alone was told was lost with its result: {next}"
    );

    drop(writer);
    mcp_task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(controller.path.parent().unwrap());
}

/// The person may be taking back the yes the clipboard was read on, so what it
/// held goes no further, whichever moment of the Act the interruption meets.
#[tokio::test]
async fn an_interrupted_act_tells_nothing_of_what_it_read_from_the_clipboard() {
    let mut controller = ScriptedController::start(|message| match message {
        waldo_protocol::ClientMessage::Act { request_id, .. } => {
            let mut acted = serde_json::to_value(match acted_with_a_slow_picture(*request_id) {
                Reply::Answer(acted) => acted,
                _ => unreachable!("the act is answered"),
            })
            .unwrap();
            acted["result"]["stop_reason"] = json!("execution_failed");
            acted["result"]["receipts"] = json!([
                {"index": 0, "status": "executed", "route": "clipboard", "error": null, "output": {
                    "type": "clipboard", "mime_type": "text/plain;charset=utf-8",
                    "data_base64": "aHVudGVyMg==", "text": "hunter2"
                }},
                {"index": 1, "status": "executed", "route": "clipboard", "error": null, "output": {
                    "type": "clipboard_preservation", "preservation_id": 41
                }},
                {"index": 2, "status": "failed", "route": null, "error": {
                    "code": "backend_failure", "retryable": true,
                    "message": "the clipboard does not offer \"image/png\"; it offers \"x-secret/kind\""
                }},
                {"index": 3, "status": "not_executed", "route": null, "error": {
                    "code": "focus_changed", "retryable": true, "message": "focus moved"
                }}
            ]);
            Reply::Answer(Box::new(serde_json::from_value(acted).unwrap()))
        }
        other => scripted_stop_answer(other),
    });
    let (mut writer, mut reader, mcp_task) = start_test_mcp(controller.path.clone()).await;

    send(
        &mut writer,
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{
            "name":"act","arguments":{"observation_id":1,"verification":[],"actions":[
                {"type":"clipboard_read","mime_type":"text/plain"},
                {"type":"clipboard_preserve"},
                {"type":"clipboard_read","mime_type":"image/png"},
                {"type":"key_chord","keys":["a"]}
            ]}
        }}),
    )
    .await;
    controller.received(1).await;
    send(
        &mut writer,
        json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":3}}),
    )
    .await;
    controller.received(2).await;
    // The call by which the agent records that the yes was taken back.
    send(
        &mut writer,
        json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{
            "name":"permission","arguments":{"live_desktop":"ask"}
        }}),
    )
    .await;
    let mut next = receive_within(&mut reader).await;
    // The Stop's answer may still be on its way when that call is answered.
    let mut id = 4;
    while next["result"]["structuredContent"]["cancelled_acts"].is_null() {
        assert!(id < 1000, "no result told of the cancelled act: {next}");
        id += 1;
        tokio::time::sleep(Duration::from_millis(5)).await;
        send(
            &mut writer,
            json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{
                "name":"permission","arguments":{}
            }}),
        )
        .await;
        next = receive_within(&mut reader).await;
    }

    let told = next.to_string();
    for read in ["hunter2", "aHVudGVyMg==", "x-secret/kind"] {
        assert!(!told.contains(read), "{read} was handed over: {told}");
    }
    let told = &next["result"]["structuredContent"]["cancelled_acts"][0];
    let message = told["message"].as_str().unwrap();
    assert!(
        message.contains("leave out anything it read from the clipboard"),
        "{message}"
    );
    let receipts = &told["receipts"];
    assert_eq!(receipts[0]["status"], "executed", "{told}");
    assert_eq!(
        receipts[1]["output"]["preservation_id"], 41,
        "only what was read is left out: {told}"
    );
    assert_eq!(receipts[2]["error"]["code"], "backend_failure", "{told}");
    assert_eq!(receipts[3]["error"]["message"], "focus moved", "{told}");

    drop(writer);
    mcp_task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(controller.path.parent().unwrap());
}

/// A Stop ends all that its connection drives, so one sent on the connection
/// that replaced the cancelled Act's would end work the Act had no part in.
#[tokio::test]
async fn an_act_cancelled_after_its_connection_was_replaced_stops_nothing_on_the_new_one() {
    let path = test_socket();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    let (record, on_the_new_one) = tokio::sync::watch::channel(Vec::new());
    let peer = tokio::spawn(async move {
        let mut stream = accept_connection(&listener, 1).await;
        let act: waldo_protocol::ClientMessage =
            waldo_socket::read_message(&mut stream).await.unwrap();
        let Reply::Answer(acted) = acted_with_a_slow_picture(act.request_id()) else {
            unreachable!("the act is answered");
        };
        waldo_socket::write_message(&mut stream, &*acted)
            .await
            .unwrap();
        drop(stream);
        let mut stream = accept_connection(&listener, 2).await;
        while let Ok(request) =
            waldo_socket::read_message::<_, waldo_protocol::ClientMessage>(&mut stream).await
        {
            let Reply::Answer(answer) = scripted_stop_answer(&request) else {
                unreachable!("every request is answered");
            };
            record.send_modify(|requests| requests.push(request));
            waldo_socket::write_message(&mut stream, &*answer)
                .await
                .unwrap();
        }
    });
    let (mut writer, mut reader, mcp_task) = start_test_mcp(path.clone()).await;
    let query = |id: u64| {
        json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{
            "name":"query","arguments":{"include_windows":false,"desktop":{"type":"private"}}
        }})
    };

    send(&mut writer, act_pressing(3, "a")).await;
    // The Act's picture is still being encoded once a query is answered on
    // the new connection. One sent before the old one was seen to have
    // failed goes unanswered with it.
    let mut id = 100;
    while on_the_new_one.borrow().is_empty() {
        id += 1;
        send(&mut writer, query(id)).await;
        let answer = receive_within(&mut reader).await;
        assert_eq!(answer["id"], id, "the act was answered too soon to cancel");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    send(
        &mut writer,
        json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":3}}),
    )
    .await;
    // The cancellation has been dealt with once a result tells of it.
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            id += 1;
            send(&mut writer, query(id)).await;
            let answer = receive(&mut reader).await;
            assert_eq!(answer["id"], id, "the cancelled act was answered");
            if answer["result"]["structuredContent"]["cancelled_acts"].is_array() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("a result says what became of the act");
    let requests = on_the_new_one.borrow().clone();
    assert!(
        requests
            .iter()
            .all(|request| matches!(request, waldo_protocol::ClientMessage::Query { .. })),
        "{requests:?}"
    );

    drop(writer);
    mcp_task.await.unwrap().unwrap();
    peer.await.unwrap();
    fs::remove_dir_all(path.parent().unwrap()).unwrap();
}

#[tokio::test]
async fn an_observe_cancelled_while_its_picture_is_encoded_leaves_nothing_to_act_on() {
    let mut controller = ScriptedController::start(|message| match message {
        waldo_protocol::ClientMessage::Observe { request_id, .. } => Reply::Answer(Box::new(
            serde_json::from_value(json!({
                "type": "observed",
                "request_id": request_id,
                "observation": slow_observation()
            }))
            .unwrap(),
        )),
        other => scripted_stop_answer(other),
    });
    let (mut writer, mut reader, mcp_task) = start_test_mcp(controller.path.clone()).await;
    let call = |id: u64, name: &str, arguments: Value| {
        json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{
            "name": name, "arguments": arguments
        }})
    };

    send(&mut writer, call(3, "observe", observe_live())).await;
    controller.received(1).await;
    // Long enough for the controller's answer to arrive, and short beside
    // the encoding of its picture.
    tokio::time::sleep(Duration::from_millis(100)).await;
    send(
        &mut writer,
        json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":3}}),
    )
    .await;
    let ask = json!({"taken_back": ["live_desktop"]});
    send(&mut writer, call(4, "permission", ask)).await;
    let next = receive_within(&mut reader).await;
    assert_eq!(next["id"], 4, "the cancelled observe was answered");

    let act = json!({
        "observation_id": 7,
        "actions": [{"type": "key_chord", "keys": ["a"]}],
        "verification": []
    });
    send(&mut writer, call(5, "act", act)).await;
    let refused = receive_within(&mut reader).await;
    assert_eq!(
        refused["result"]["structuredContent"]["error"]["code"], "stale_observation",
        "{refused}"
    );

    drop(writer);
    mcp_task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(controller.path.parent().unwrap());
}

/// What a [`ScriptedController`] does with a request it reads.
enum Reply {
    Answer(Box<waldo_protocol::ServerMessage>),
    /// Answers only when the test releases it, oldest first.
    Hold,
    /// Closes the connection unanswered; no other connection is accepted.
    Close,
}

/// A controller that accepts one connection, completes its handshake,
/// records every request in the order it reads them, and replies as its
/// script says. Releasing a held request answers it with a failure.
struct ScriptedController {
    path: PathBuf,
    received: tokio::sync::watch::Receiver<Vec<waldo_protocol::ClientMessage>>,
    release: tokio::sync::mpsc::UnboundedSender<()>,
}

impl ScriptedController {
    fn start(script: impl Fn(&waldo_protocol::ClientMessage) -> Reply + Send + 'static) -> Self {
        use waldo_protocol::{Capabilities, ClientMessage, ConnectionId, ServerMessage};
        let path = test_socket();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let (record, received) = tokio::sync::watch::channel(Vec::new());
        let (release, mut released) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            drop(listener);
            let (mut reader, mut writer) = stream.into_split();
            let hello: ClientMessage = waldo_socket::read_message(&mut reader).await.unwrap();
            waldo_socket::write_message(
                &mut writer,
                &ServerMessage::Connected {
                    request_id: hello.request_id(),
                    connection_id: ConnectionId::new(1),
                    capabilities: Capabilities::unavailable(),
                    live_desktop: None,
                },
            )
            .await
            .unwrap();
            // Reading a frame is not cancel-safe, so a task of its own reads.
            let (requests_tx, mut requests) = tokio::sync::mpsc::unbounded_channel();
            tokio::spawn(async move {
                while let Ok(request) =
                    waldo_socket::read_message::<_, ClientMessage>(&mut reader).await
                {
                    if requests_tx.send(request).is_err() {
                        return;
                    }
                }
            });
            let mut held = std::collections::VecDeque::new();
            loop {
                tokio::select! {
                    request = requests.recv() => {
                        let Some(request) = request else { return };
                        let reply = script(&request);
                        let request_id = request.request_id();
                        record.send_modify(|received| received.push(request));
                        match reply {
                            Reply::Answer(response) => {
                                waldo_socket::write_message(&mut writer, &*response).await.unwrap();
                            }
                            Reply::Hold => held.push_back(request_id),
                            Reply::Close => return,
                        }
                    }
                    Some(()) = released.recv() => {
                        let request_id = held.pop_front().expect("a held request to release");
                        waldo_socket::write_message(
                            &mut writer,
                            &ServerMessage::Error {
                                request_id: Some(request_id),
                                error: ProtocolError::backend_failure("scripted answer", false),
                            },
                        )
                        .await
                        .unwrap();
                    }
                }
            }
        });
        Self {
            path,
            received,
            release,
        }
    }

    /// Waits until the controller has read `count` requests after the
    /// handshake, and returns them all.
    async fn received(&mut self, count: usize) -> Vec<waldo_protocol::ClientMessage> {
        tokio::time::timeout(
            Duration::from_secs(30),
            self.received.wait_for(|received| received.len() >= count),
        )
        .await
        .expect("the controller read the requests")
        .unwrap()
        .clone()
    }
}

/// An `act` tool call pressing `key`, so the request that reaches the
/// controller says which call it came from.
fn act_pressing(id: u64, key: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{
        "name":"act","arguments":{"observation_id":1,"actions":[{"type":"key_chord","keys":[key]}],"verification":[]}
    }})
}

fn stop_call(id: u64) -> Value {
    json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":"stop","arguments":{}}})
}

/// The key each Act that reached the controller pressed, in the order they
/// arrived, with `stop` for each Stop.
fn sent_order(received: &[waldo_protocol::ClientMessage]) -> Vec<String> {
    received
        .iter()
        .filter_map(|message| match message {
            waldo_protocol::ClientMessage::Act { request, .. } => match &request.actions[..] {
                [Action::KeyChord { keys }] => Some(keys.join("+")),
                other => panic!("unexpected actions {other:?}"),
            },
            waldo_protocol::ClientMessage::Stop { .. } => Some("stop".into()),
            _ => None,
        })
        .collect()
}

fn scripted_stop_answer(message: &waldo_protocol::ClientMessage) -> Reply {
    match message {
        waldo_protocol::ClientMessage::Stop { request_id, .. } => {
            Reply::Answer(Box::new(waldo_protocol::ServerMessage::Stopped {
                request_id: *request_id,
                result: waldo_protocol::StopResult {
                    released_sessions: Vec::new(),
                    cleanup_limitation: None,
                },
            }))
        }
        other => Reply::Answer(Box::new(waldo_protocol::ServerMessage::Error {
            request_id: Some(other.request_id()),
            error: ProtocolError::backend_failure("scripted answer", false),
        })),
    }
}

async fn receive_within(
    reader: &mut tokio::io::Lines<BufReader<tokio::io::DuplexStream>>,
) -> Value {
    tokio::time::timeout(Duration::from_secs(30), receive(reader))
        .await
        .expect("the server answered")
}

// Several worker threads, so tasks spawned in line order can start in another.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_act_sent_straight_after_a_stop_reaches_the_controller_after_it() {
    let mut controller = ScriptedController::start(scripted_stop_answer);
    let (mut writer, mut reader, mcp_task) = start_test_mcp(controller.path.clone()).await;

    let rounds = 20;
    for round in 0..rounds {
        let stop = stop_call(10 + 2 * round);
        let act = act_pressing(11 + 2 * round, "a");
        // One write, so the Act's line is read before the Stop is sent.
        writer
            .write_all(format!("{stop}\n{act}\n").as_bytes())
            .await
            .unwrap();
        for _ in 0..2 {
            let answer = receive_within(&mut reader).await;
            if answer["id"] == 11 + 2 * round {
                assert_ne!(
                    answer["result"]["structuredContent"]["error"]["code"], "cancelled",
                    "an Act sent after a Stop was withdrawn by it: {answer}"
                );
            }
        }
    }
    let order = sent_order(&controller.received(2 * rounds as usize).await);
    assert_eq!(order, ["stop", "a"].repeat(rounds as usize));

    drop(writer);
    mcp_task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(controller.path.parent().unwrap());
}

#[tokio::test]
async fn an_act_a_stop_withdrew_is_cancelled_when_the_controller_connection_is_gone() {
    let mut controller = ScriptedController::start(|message| match message {
        waldo_protocol::ClientMessage::Stop { .. } => Reply::Close,
        _ => Reply::Hold,
    });
    let (mut writer, mut reader, mcp_task) = start_test_mcp(controller.path.clone()).await;

    send(&mut writer, act_pressing(3, "a")).await;
    controller.received(1).await;
    send(&mut writer, act_pressing(4, "b")).await;
    send(&mut writer, stop_call(5)).await;
    let mut answered = std::collections::BTreeMap::new();
    for _ in 0..3 {
        let answer = receive_within(&mut reader).await;
        answered.insert(answer["id"].as_u64().unwrap(), answer);
    }

    let withdrawn = &answered[&4]["result"]["structuredContent"]["error"];
    assert_eq!(withdrawn["code"], "cancelled", "{}", answered[&4]);
    assert_eq!(withdrawn["retryable"], false, "{}", answered[&4]);
    assert_eq!(
        sent_order(&controller.received(2).await),
        ["a", "stop"],
        "the withdrawn Act reached the controller"
    );

    drop(writer);
    mcp_task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(controller.path.parent().unwrap());
}

#[tokio::test]
async fn cancelling_the_middle_one_of_three_waiting_acts_withdraws_it_alone() {
    let mut controller = ScriptedController::start(|_| Reply::Hold);
    let (mut writer, mut reader, mcp_task) = start_test_mcp(controller.path.clone()).await;

    send(&mut writer, act_pressing(3, "a")).await;
    controller.received(1).await;
    send(&mut writer, act_pressing(4, "b")).await;
    send(&mut writer, act_pressing(5, "c")).await;
    send(
        &mut writer,
        json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":4}}),
    )
    .await;
    // Input is read in order, so the ping is answered after the
    // cancellation has been taken.
    send(&mut writer, json!({"jsonrpc":"2.0","id":6,"method":"ping"})).await;
    assert_eq!(receive_within(&mut reader).await["id"], 6);

    controller.release.send(()).unwrap();
    assert_eq!(receive_within(&mut reader).await["id"], 3);
    let received = controller.received(2).await;
    controller.release.send(()).unwrap();
    assert_eq!(receive_within(&mut reader).await["id"], 5);
    assert_eq!(sent_order(&received), ["a", "c"]);

    drop(writer);
    mcp_task.await.unwrap().unwrap();
    assert!(
        reader.next_line().await.unwrap().is_none(),
        "the cancelled Act was answered"
    );
    assert_eq!(sent_order(&controller.received(2).await), ["a", "c"]);
    let _ = fs::remove_dir_all(controller.path.parent().unwrap());
}

#[tokio::test]
async fn a_stop_withdraws_an_act_whose_handshake_is_still_pending() {
    let path = test_socket();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    let (mut writer, mut reader, task) = start_test_mcp(path.clone()).await;
    send(&mut writer, act_pressing(3, "a")).await;
    let (mut stream, _) = tokio::time::timeout(Duration::from_secs(30), listener.accept())
        .await
        .unwrap()
        .unwrap();
    let hello: waldo_protocol::ClientMessage =
        waldo_socket::read_message(&mut stream).await.unwrap();
    assert!(matches!(hello, waldo_protocol::ClientMessage::Hello { .. }));
    // With the handshake held open, a ping confirms the server has read Stop.
    send(&mut writer, stop_call(4)).await;
    send(&mut writer, json!({"jsonrpc":"2.0","id":5,"method":"ping"})).await;
    assert_eq!(receive_within(&mut reader).await["id"], 5);
    drop(stream);
    drop(listener);
    let mut answers = std::collections::BTreeMap::new();
    for _ in 0..2 {
        let answer = receive_within(&mut reader).await;
        answers.insert(answer["id"].as_u64().unwrap(), answer);
    }
    assert_eq!(
        answers[&3]["result"]["structuredContent"]["error"]["code"],
        "cancelled"
    );
    drop(writer);
    task.await.unwrap().unwrap();
    fs::remove_dir_all(path.parent().unwrap()).unwrap();
}

/// With no yes standing, an Act on an observation the new connection does not
/// know is refused before it is ready to send; with one, it is sent.
#[tokio::test]
async fn an_act_withdrawn_during_a_handshake_that_then_succeeds_is_cancelled_not_stale() {
    for told in [json!({}), told_it_may("live_desktop", "once")] {
        withdraw_an_act_during_a_handshake(told).await;
    }
}

/// Withdraws an Act with a Stop while its connection is being made, `told`
/// being what the agent reported to `permission` before it.
async fn withdraw_an_act_during_a_handshake(told: Value) {
    let path = test_socket();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    let (mut writer, mut reader, task) = start_test_mcp(path.clone()).await;
    send(
        &mut writer,
        json!({"jsonrpc":"2.0","id":"back","method":"tools/call","params":{
            "name":"permission","arguments":told
        }}),
    )
    .await;
    assert_eq!(receive_within(&mut reader).await["id"], "back");
    send(&mut writer, act_pressing(3, "a")).await;
    let (mut stream, _) = tokio::time::timeout(Duration::from_secs(30), listener.accept())
        .await
        .unwrap()
        .unwrap();
    let hello: waldo_protocol::ClientMessage =
        waldo_socket::read_message(&mut stream).await.unwrap();
    send(&mut writer, stop_call(4)).await;
    send(&mut writer, json!({"jsonrpc":"2.0","id":5,"method":"ping"})).await;
    assert_eq!(receive_within(&mut reader).await["id"], 5);
    waldo_socket::write_message(
        &mut stream,
        &waldo_protocol::ServerMessage::Connected {
            request_id: hello.request_id(),
            connection_id: waldo_protocol::ConnectionId::new(1),
            capabilities: waldo_protocol::Capabilities::unavailable(),
            live_desktop: None,
        },
    )
    .await
    .unwrap();
    let act = receive_within(&mut reader).await;
    assert_eq!(act["id"], 3, "{act}");
    assert_eq!(
        act["result"]["structuredContent"]["error"]["code"], "cancelled",
        "{act}"
    );
    drop(writer);
    task.await.unwrap().unwrap();
    fs::remove_dir_all(path.parent().unwrap()).unwrap();
}

/// A desktop that counts how often anything looks at it or works on it.
#[derive(Clone, Default)]
struct WatchedDesktop {
    touched: Arc<AtomicUsize>,
}

impl WatchedDesktop {
    fn touched(&self) -> usize {
        self.touched.load(Ordering::SeqCst)
    }

    fn touch(&self) {
        self.touched.fetch_add(1, Ordering::SeqCst);
    }

    fn backends(&self) -> waldo_service::DesktopBackends {
        waldo_service::DesktopBackends {
            inspector: Arc::new(self.clone()),
            capturer: Arc::new(self.clone()),
            accessibility: None,
            accessibility_failure: None,
            executor: Arc::new(self.clone()),
        }
    }
}

impl SessionInspector for WatchedDesktop {
    fn inspect(&self, include_windows: bool) -> Result<NiriSnapshot, waldo_niri::InspectionError> {
        self.touch();
        FixedInspector.inspect(include_windows)
    }
}

impl ScreenCapturer for WatchedDesktop {
    fn available(&self) -> bool {
        true
    }

    fn capture_output(&self, output_name: &str) -> Result<Capture, CaptureError> {
        self.touch();
        FixedCapturer.capture_output(output_name)
    }

    fn capture_region(
        &self,
        output_name: &str,
        _x: i32,
        _y: i32,
        _width: i32,
        _height: i32,
    ) -> Result<Capture, CaptureError> {
        self.capture_output(output_name)
    }
}

impl ActionExecutor for WatchedDesktop {
    fn execute(
        &self,
        _action: &Action,
        _cancellation: &ExecutionToken,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        self.touch();
        Ok(waldo_protocol::ActionRoute::VirtualKeyboard.into())
    }

    fn supports(&self, _route: waldo_protocol::ActionRoute) -> bool {
        true
    }
}

/// An MCP session on a controller whose live desktop is watched, and whose
/// agent has said nothing of permission.
struct AskingSession {
    writer: tokio::io::DuplexStream,
    reader: tokio::io::Lines<BufReader<tokio::io::DuplexStream>>,
    next_id: u64,
}

impl AskingSession {
    async fn start(path: PathBuf, standing: &std::path::Path) -> Self {
        let (mut writer, server_reader) = tokio::io::duplex(64 * 1024);
        let (server_writer, reader) = tokio::io::duplex(512 * 1024);
        let server = McpServer::new(path)
            .with_standing_permissions(waldo_settings::StandingPermissions::in_directory(standing));
        tokio::spawn(async move { server.run(server_reader, server_writer).await });
        let mut reader = BufReader::new(reader).lines();
        open_session_unpermitted(&mut writer, &mut reader).await;
        Self {
            writer,
            reader,
            next_id: 2,
        }
    }

    async fn call(&mut self, name: &str, arguments: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        send(
            &mut self.writer,
            json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{
                "name": name, "arguments": arguments
            }}),
        )
        .await;
        let answer = receive_within(&mut self.reader).await;
        assert_eq!(answer["id"], id);
        answer["result"].clone()
    }

    async fn query(&mut self, desktop: Value) -> Value {
        self.call(
            "query",
            json!({"include_windows": false, "desktop": desktop}),
        )
        .await
    }

    async fn observe(&mut self, desktop: Value) -> Value {
        self.call(
            "observe",
            json!({
                "source": {"type": "output", "output_id": "DP-1"},
                "include_accessibility": false,
                "desktop": desktop
            }),
        )
        .await
    }

    async fn press(&mut self, observation: &Value) -> Value {
        self.call(
            "act",
            json!({
                "observation_id": observation["structuredContent"]["observation"]["id"],
                "actions": [{"type": "key_chord", "keys": ["Return"]}],
                "verification": []
            }),
        )
        .await
    }

    /// What stands now for the live desktop and for accounts.
    async fn permission(&mut self, said: Value) -> (Value, Value) {
        let result = self.call("permission", said).await;
        assert!(result.get("isError").is_none(), "{result}");
        let stands = &result["structuredContent"];
        assert_eq!(stands["type"], "permission", "{result}");
        (stands["live_desktop"].clone(), stands["accounts"].clone())
    }
}

/// Checks that an Act was let through and did all it was asked: a batch whose
/// input failed is a result of the same type.
fn assert_pressed(result: &Value) {
    assert_eq!(result["structuredContent"]["type"], "acted", "{result}");
    assert!(result.get("isError").is_none(), "{result}");
    let receipts = result["structuredContent"]["result"]["receipts"]
        .as_array()
        .unwrap();
    assert_eq!(receipts.len(), 1, "{result}");
    assert_eq!(receipts[0]["status"], "executed", "{result}");
}

/// Whether an answer is a result of this type and no failure. A JSON-RPC error
/// has no result, and so no `isError` either.
fn served(answer: &Value, result: &str) -> bool {
    answer["result"]["structuredContent"]["type"] == result
        && answer["result"].get("isError").is_none()
}

fn needs_permission(result: &Value) -> bool {
    if result["structuredContent"]["error"]["code"] != "permission_needed" {
        return false;
    }
    assert_eq!(result["isError"], true, "{result}");
    assert_eq!(result["structuredContent"]["error"]["retryable"], false);
    assert_eq!(result["content"].as_array().unwrap().len(), 1, "{result}");
    true
}

#[tokio::test]
async fn the_live_desktop_is_left_alone_until_the_person_has_said_yes() {
    let path = test_socket();
    let live = WatchedDesktop::default();
    let service = ControllerService::bind_with_desktops(
        &path,
        Duration::from_secs(30),
        live.backends(),
        Arc::new(FakeDesktops),
    )
    .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let service_task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let standing = path.parent().unwrap().join("permissions");
    let mut session = AskingSession::start(path.clone(), &standing).await;

    // A private desktop is the agent's own, and needs nobody's word. Its
    // Query names the live desktop, so an agent can ask for that by its code.
    let own = session.query(json!({"type": "private"})).await;
    let own = &own["structuredContent"]["result"];
    let live_id = own["desktops"]
        .as_array()
        .unwrap()
        .iter()
        .find(|desktop| desktop["kind"] == "live")
        .unwrap()["id"]
        .clone();
    let own_id = own["desktop_id"].clone();
    let observed = session
        .observe(json!({"type": "existing", "desktop_id": own_id}))
        .await;
    assert_eq!(observed["content"][1]["type"], "image", "{observed}");
    let acted = session.press(&observed).await;
    assert_pressed(&acted);

    let before = live.touched();
    for desktop in [
        json!({"type": "live"}),
        json!({"type": "existing", "desktop_id": live_id}),
    ] {
        assert!(needs_permission(&session.query(desktop.clone()).await));
        assert!(needs_permission(&session.observe(desktop).await));
    }
    assert_eq!(live.touched(), before, "the live desktop was looked at");

    // The accounts' answer is another matter.
    assert_eq!(
        session.permission(told_it_may("accounts", "once")).await,
        (json!("ask"), json!("once"))
    );
    assert!(needs_permission(
        &session.query(json!({"type": "live"})).await
    ));

    assert_eq!(
        session
            .permission(told_it_may("live_desktop", "once"))
            .await,
        (json!("once"), json!("once"))
    );
    let seen = session.observe(json!({"type": "live"})).await;
    assert_eq!(seen["content"][1]["type"], "image", "{seen}");
    let acted = session.press(&seen).await;
    assert_pressed(&acted);

    // Taken back, it holds for what the agent has already seen as well.
    assert_eq!(
        session
            .permission(json!({"taken_back": ["live_desktop"]}))
            .await,
        (json!("ask"), json!("once"))
    );
    let before = live.touched();
    assert!(needs_permission(&session.press(&seen).await));
    let after_act = json!({"structuredContent": {
        "observation": acted["structuredContent"]["result"]["observation"]
    }});
    assert!(needs_permission(&session.press(&after_act).await));
    assert_eq!(live.touched(), before, "the live desktop was worked on");
    let stopped = session.call("stop", json!({})).await;
    assert_eq!(stopped["structuredContent"]["type"], "stopped", "{stopped}");

    // Nor does it work on what an observation it was never given may show,
    // as it might cite after cancelling an Observe.
    let never_returned = json!({"structuredContent": {"observation": {"id": 4242}}});
    let refused = session.press(&never_returned).await;
    let error = &refused["structuredContent"]["error"];
    assert_eq!(error["code"], "stale_observation", "{refused}");
    assert!(
        error["message"].as_str().unwrap().contains("which desktop"),
        "{refused}"
    );
    assert_eq!(live.touched(), before, "the live desktop was worked on");

    // A yes for this once is not the next session's.
    let mut next = AskingSession::start(path.clone(), &standing).await;
    assert_eq!(
        next.permission(json!({})).await,
        (json!("ask"), json!("ask"))
    );

    shutdown_tx.send(()).unwrap();
    service_task.await.unwrap().unwrap();
    fs::remove_dir_all(path.parent().unwrap()).unwrap();
}

#[tokio::test]
async fn a_yes_for_good_covers_every_session_until_the_person_takes_it_back() {
    let path = test_socket();
    let service = ControllerService::bind_with_desktops(
        &path,
        Duration::from_secs(30),
        fixed_backends(),
        Arc::new(FakeDesktops),
    )
    .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let service_task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let standing = path.parent().unwrap().join("permissions");
    let mut asked = AskingSession::start(path.clone(), &standing).await;
    let mut other = AskingSession::start(path.clone(), &standing).await;

    asked
        .permission(told_it_may("live_desktop", "always"))
        .await;
    assert_eq!(
        other.permission(json!({})).await,
        (json!("always"), json!("ask"))
    );
    let seen = other.observe(json!({"type": "live"})).await;
    assert_eq!(seen["content"][1]["type"], "image", "{seen}");
    // An agent told yes again in a request does not turn it into a yes that
    // outlives the person's change of mind.
    assert_eq!(
        other
            .permission(told_it_may("live_desktop", "once"))
            .await
            .0,
        "always"
    );

    waldo_settings::StandingPermissions::in_directory(&standing)
        .take_back(waldo_settings::Permission::LiveDesktop)
        .unwrap();
    for session in [&mut asked, &mut other] {
        assert!(needs_permission(
            &session.query(json!({"type": "live"})).await
        ));
    }

    shutdown_tx.send(()).unwrap();
    service_task.await.unwrap().unwrap();
    fs::remove_dir_all(path.parent().unwrap()).unwrap();
}

#[tokio::test]
async fn a_yes_that_cannot_be_kept_for_good_holds_for_the_session_and_says_so() {
    let path = test_socket();
    let directory = path.parent().unwrap().to_owned();
    fs::create_dir_all(&directory).unwrap();
    // A file where the directory would be made.
    let standing = directory.join("permissions");
    fs::write(&standing, "").unwrap();
    let mut session = AskingSession::start(path, &standing).await;

    let kept = session
        .call("permission", told_it_may("live_desktop", "always"))
        .await;
    assert_eq!(kept["isError"], true, "{kept}");
    let stands = &kept["structuredContent"];
    assert_eq!(stands["live_desktop"], "once");
    assert!(
        stands["limitation"]
            .as_str()
            .unwrap()
            .contains(standing.to_str().unwrap()),
        "{kept}"
    );

    fs::remove_dir_all(directory).unwrap();
}

/// A report is refused until it holds the person's words, what they do and what
/// they are about. A plain yes is none.
#[tokio::test]
async fn a_report_without_the_persons_words_records_nothing() {
    let controller = WatchedController::start();
    let mut session = AskingSession::start(controller.path.clone(), &controller.standing()).await;
    let whole = told_it_may("live_desktop", "always");
    let mut lacking = vec![json!({"live_desktop": "once"})];
    for (field, value) in [
        ("exact_words", Some(json!(" "))),
        ("exact_words", None),
        ("meaning", Some(json!("yes"))),
        ("meaning", None),
        ("subjects", Some(json!([]))),
        ("subjects", None),
    ] {
        let mut report = whole.clone();
        let statement = report["said"][0].as_object_mut().unwrap();
        match value {
            Some(value) => statement.insert(field.into(), value),
            None => statement.remove(field),
        };
        lacking.push(report);
    }
    for report in lacking {
        let refused = session.call("permission", report.clone()).await;
        assert_eq!(
            refused["structuredContent"]["error"]["code"], "invalid_request",
            "{report}: {refused}"
        );
    }
    assert_eq!(
        session.permission(json!({})).await,
        (json!("ask"), json!("ask"))
    );
    controller.end().await;
}

/// A client that can put a question to the person, on a controller whose
/// live desktop is watched. It takes whatever message comes next, since a
/// question comes while the call it belongs to is still waiting.
struct QuestionedClient {
    writer: tokio::io::DuplexStream,
    reader: tokio::io::Lines<BufReader<tokio::io::DuplexStream>>,
    /// What it calls itself in a 2026-07-28 request.
    name: &'static str,
}

impl QuestionedClient {
    /// A client that opens an earlier revision's session.
    async fn open(path: PathBuf, standing: &std::path::Path) -> Self {
        Self::open_as("waldo-test", path, standing).await
    }

    /// The same, by the name an app gives.
    async fn open_as(name: &str, path: PathBuf, standing: &std::path::Path) -> Self {
        let mut client = Self::connect(path, standing);
        send(
            &mut client.writer,
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
                "protocolVersion":"2025-11-25",
                "capabilities":{"elicitation":{}},
                "clientInfo":{"name":name,"version":"1"}
            }}),
        )
        .await;
        assert_eq!(client.next().await["id"], 1);
        client
            .send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
            .await;
        client
    }

    /// A client that speaks 2026-07-28, or has yet to open a session.
    fn connect(path: PathBuf, standing: &std::path::Path) -> Self {
        let (writer, server_reader) = tokio::io::duplex(64 * 1024);
        let (server_writer, reader) = tokio::io::duplex(512 * 1024);
        let server = McpServer::new(path)
            .with_standing_permissions(waldo_settings::StandingPermissions::in_directory(standing));
        tokio::spawn(async move { server.run(server_reader, server_writer).await });
        Self {
            writer,
            reader: BufReader::new(reader).lines(),
            name: "waldo-test",
        }
    }

    async fn send(&mut self, message: Value) {
        send(&mut self.writer, message).await;
    }

    async fn next(&mut self) -> Value {
        receive_within(&mut self.reader).await
    }

    async fn call(&mut self, id: u64, name: &str, arguments: Value) {
        self.send(
            json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{
                "name": name, "arguments": arguments
            }}),
        )
        .await;
    }

    /// The next message, which must be a question, and its id.
    async fn question(&mut self) -> (Value, Value) {
        let question = self.next().await;
        assert_eq!(question["method"], "elicitation/create", "{question}");
        assert!(
            question["params"]["requestedSchema"]
                .get("required")
                .is_none(),
            "{question}"
        );
        (question["id"].clone(), question["params"].clone())
    }

    async fn reply(&mut self, question: Value, result: Value) {
        self.send(json!({"jsonrpc":"2.0","id":question,"result":result}))
            .await;
    }

    /// Makes a 2026-07-28 call and returns its result. One made again brings
    /// the result that asked for that, and the replies.
    async fn modern(
        &mut self,
        id: u64,
        name: &str,
        arguments: Value,
        again: Option<(&Value, Value)>,
    ) -> Value {
        let mut call = modern_call(id, name, arguments);
        call["params"]["_meta"]["io.modelcontextprotocol/clientCapabilities"] =
            json!({"elicitation": {"form": {}}});
        call["params"]["_meta"]["io.modelcontextprotocol/clientInfo"] =
            json!({"name": self.name, "version": "1"});
        if let Some((asked, replies)) = again {
            assert_eq!(asked["resultType"], "input_required", "{asked}");
            call["params"]["inputResponses"] = replies;
            call["params"]["requestState"] = asked["requestState"].clone();
        }
        self.send(call).await;
        let answer = self.next().await;
        assert_eq!(answer["id"], id, "{answer}");
        answer["result"].clone()
    }
}

/// A controller on a watched live desktop, for the length of a test.
struct WatchedController {
    path: PathBuf,
    live: WatchedDesktop,
    /// How often the controller had looked at the live desktop once it was
    /// up, to learn what the desktop can do.
    touched_at_start: usize,
    shutdown: oneshot::Sender<()>,
    task: tokio::task::JoinHandle<Result<(), waldo_service::ServiceError>>,
}

impl WatchedController {
    fn start() -> Self {
        let path = test_socket();
        let live = WatchedDesktop::default();
        let service = ControllerService::bind_with_desktops(
            &path,
            Duration::from_secs(30),
            live.backends(),
            Arc::new(FakeDesktops),
        )
        .unwrap();
        let touched_at_start = live.touched();
        let (shutdown, shut_down) = oneshot::channel();
        let task = tokio::spawn(service.run_until(async {
            let _ = shut_down.await;
        }));
        Self {
            path,
            live,
            touched_at_start,
            shutdown,
            task,
        }
    }

    fn standing(&self) -> PathBuf {
        self.path.parent().unwrap().join("permissions")
    }

    async fn end(self) {
        self.shutdown.send(()).unwrap();
        self.task.await.unwrap().unwrap();
        fs::remove_dir_all(self.path.parent().unwrap()).unwrap();
    }
}

/// What a `permission` call's result says stands and came of it, without the
/// `message`, which it has just where the agent may not go ahead.
fn told_what_stands(result: &Value) -> Value {
    let mut stands = result["structuredContent"].clone();
    let refused = stands["outcome"].is_string() && stands["outcome"] != "permitted";
    let message = stands.as_object_mut().unwrap().remove("message");
    assert_eq!(message.is_some(), refused, "{result}");
    stands
}

/// The fields of a question, in the order of their names.
fn offered_for_good(asked: &Value) -> Vec<&str> {
    let fields = asked["requestedSchema"]["properties"].as_object().unwrap();
    let mut names: Vec<_> = fields.keys().map(String::as_str).collect();
    names.sort_unstable();
    names
}

fn query_live() -> Value {
    json!({"include_windows": false, "desktop": {"type": "live"}})
}

fn observe_live() -> Value {
    json!({
        "source": {"type": "output", "output_id": "DP-1"},
        "include_accessibility": false,
        "desktop": {"type": "live"}
    })
}

#[tokio::test]
async fn a_live_request_has_the_app_ask_and_an_empty_acceptance_is_a_yes_for_this_once() {
    let controller = WatchedController::start();
    let standing = controller.standing();
    let mut client = QuestionedClient::open(controller.path.clone(), &standing).await;

    // Two requests made together put one question, and both go by its answer.
    client.call(2, "query", query_live()).await;
    client.call(3, "observe", observe_live()).await;
    let (question, asked) = client.question().await;
    assert!(
        asked["message"].as_str().unwrap().contains("your desktop"),
        "{asked}"
    );
    assert_eq!(
        controller.live.touched(),
        controller.touched_at_start,
        "it was looked at unasked"
    );
    client.reply(question, json!({"action": "accept"})).await;
    let answers = [client.next().await, client.next().await];
    for (id, result) in [(2, "queried"), (3, "observed")] {
        let answer = answers.iter().find(|answer| answer["id"] == id).unwrap();
        assert!(served(answer, result), "{answer}");
    }

    client.call(4, "permission", json!({})).await;
    assert_eq!(
        client.next().await["result"]["structuredContent"],
        json!({"type": "permission", "live_desktop": "once", "accounts": "ask"})
    );
    assert!(!standing.exists(), "a yes for this once was kept for good");
    controller.end().await;
}

#[tokio::test]
async fn a_yes_for_good_in_the_app_covers_the_next_session_unasked() {
    let controller = WatchedController::start();
    let standing = controller.standing();
    let mut client = QuestionedClient::open(controller.path.clone(), &standing).await;
    client.call(2, "query", query_live()).await;
    let (question, _) = client.question().await;
    client
        .reply(
            question,
            json!({"action": "accept", "content": {"always_live_desktop": true}}),
        )
        .await;
    let answer = client.next().await;
    assert!(served(&answer, "queried"), "{answer}");

    let mut next = QuestionedClient::open(controller.path.clone(), &standing).await;
    next.call(2, "observe", observe_live()).await;
    let seen = next.next().await;
    assert_eq!(seen["result"]["content"][1]["type"], "image", "{seen}");
    controller.end().await;
}

#[tokio::test]
async fn a_no_or_no_answer_in_the_app_leaves_the_live_desktop_alone() {
    let controller = WatchedController::start();
    let standing = controller.standing();
    let mut client = QuestionedClient::open(controller.path.clone(), &standing).await;

    // Closed unanswered, it is asked again when next needed.
    client.call(2, "query", query_live()).await;
    let (question, _) = client.question().await;
    client.reply(question, json!({"action": "cancel"})).await;
    let refused = client.next().await["result"].clone();
    assert!(needs_permission(&refused));
    let message = &refused["structuredContent"]["error"]["message"];
    assert!(message.as_str().unwrap().contains("without an answer"));

    // After a no it is not, until they have said something else.
    client.call(3, "query", query_live()).await;
    let (question, _) = client.question().await;
    client.reply(question, json!({"action": "decline"})).await;
    let refused = client.next().await["result"].clone();
    assert!(needs_permission(&refused));
    let message = &refused["structuredContent"]["error"]["message"];
    assert!(message.as_str().unwrap().contains("the answer was no"));
    client.call(4, "observe", observe_live()).await;
    assert!(needs_permission(&client.next().await["result"]));
    client
        .call(5, "permission", json!({"needed": ["live_desktop"]}))
        .await;
    let stands = client.next().await["result"]["structuredContent"].clone();
    assert_eq!(stands["outcome"], "declined", "{stands}");
    assert_eq!(stands["live_desktop"], "declined");
    assert_eq!(&stands["message"], message, "the refusal says otherwise");
    assert_eq!(
        controller.live.touched(),
        controller.touched_at_start,
        "it was looked at"
    );

    client
        .call(6, "permission", told_it_may("live_desktop", "once"))
        .await;
    let stands = client.next().await["result"]["structuredContent"].clone();
    assert_eq!(stands["outcome"], "permitted", "{stands}");
    assert!(stands.get("message").is_none(), "{stands}");
    client.call(7, "query", query_live()).await;
    let answer = client.next().await;
    assert!(served(&answer, "queried"), "{answer}");
    controller.end().await;
}

#[tokio::test]
async fn a_person_who_has_said_that_the_agent_may_is_not_asked_by_the_app() {
    let controller = WatchedController::start();
    let standing = controller.standing();
    let mut client = QuestionedClient::open(controller.path.clone(), &standing).await;

    // The request sent straight after the report goes by it.
    client
        .call(2, "permission", told_it_may("live_desktop", "once"))
        .await;
    client.call(3, "observe", observe_live()).await;
    let mut stands = json!({
        "type": "permission",
        "live_desktop": "once",
        "accounts": "ask",
        "outcome": "permitted",
        "asked_now": false
    });
    assert_eq!(client.next().await["result"]["structuredContent"], stands);
    let seen = client.next().await;
    assert!(served(&seen, "observed"), "{seen}");
    let seen = &seen["result"]["structuredContent"];
    assert!(seen.get("permission_asked_now").is_none(), "{seen}");
    assert!(!standing.exists(), "a yes for this once was kept for good");

    // For good, and for their accounts, their word is as good.
    let both = json!({"said": [{
        "exact_words": "You can always use my desktop and all my logins.",
        "meaning": "gives_permission",
        "subjects": ["live_desktop", "accounts"],
        "term": "always"
    }]});
    client.call(4, "permission", both).await;
    stands["live_desktop"] = json!("always");
    stands["accounts"] = json!("always");
    assert_eq!(client.next().await["result"]["structuredContent"], stands);
    let mut next = QuestionedClient::open(controller.path.clone(), &standing).await;
    next.call(2, "query", query_live()).await;
    let answer = next.next().await;
    assert!(served(&answer, "queried"), "{answer}");
    controller.end().await;
}

/// The words of a request that only gives a job, and of a yes that ended with
/// the app, leave the person to be asked, however the agent came by them.
#[tokio::test]
async fn words_that_give_no_permission_have_the_app_ask() {
    let controller = WatchedController::start();
    let standing = controller.standing();
    let mut client = QuestionedClient::open(controller.path.clone(), &standing).await;
    let mut id = 2;
    for (words, meaning) in [
        ("Finish the letter I have open.", "only_gives_work"),
        ("You may always use my desktop.", "no_longer_holds"),
    ] {
        for (action, stands, outcome) in [
            ("cancel", "ask", "dismissed"),
            ("decline", "declined", "declined"),
        ] {
            let report = json!({
                "taken_back": ["live_desktop"],
                "said": [{
                    "exact_words": words,
                    "meaning": meaning,
                    "subjects": ["live_desktop"],
                    "term": "always"
                }]
            });
            client.call(id, "permission", report).await;
            let (question, asked) = client.question().await;
            assert_eq!(offered_for_good(&asked), ["always_live_desktop"]);
            client.reply(question, json!({"action": action})).await;
            assert_eq!(
                told_what_stands(&client.next().await["result"]),
                json!({
                    "type": "permission",
                    "live_desktop": stands,
                    "accounts": "ask",
                    "outcome": outcome,
                    "asked_now": true
                }),
                "{words}"
            );
            id += 1;
        }
    }
    // Reported again, they do not undo the no.
    let report = json!({"said": [{
        "exact_words": "Finish the letter I have open.",
        "meaning": "only_gives_work",
        "subjects": ["live_desktop"]
    }]});
    client.call(id, "permission", report).await;
    let stands = client.next().await["result"]["structuredContent"].clone();
    assert_eq!(stands["outcome"], "declined", "{stands}");
    client.call(id + 1, "observe", observe_live()).await;
    assert!(needs_permission(&client.next().await["result"]));
    assert_eq!(
        controller.live.touched(),
        controller.touched_at_start,
        "it was looked at"
    );
    assert!(!standing.exists(), "a yes nobody gave was kept for good");
    controller.end().await;
}

#[tokio::test]
async fn an_app_that_fails_to_put_the_question_has_the_agent_ask_in_the_conversation() {
    let controller = WatchedController::start();
    let mut client = QuestionedClient::open(controller.path.clone(), &controller.standing()).await;
    client.call(2, "query", query_live()).await;
    let (question, _) = client.question().await;
    client
        .send(json!({"jsonrpc":"2.0","id":question,"error":{"code":-32601,"message":"no"}}))
        .await;
    let refused = client.next().await["result"].clone();
    assert!(needs_permission(&refused));
    let message = &refused["structuredContent"]["error"]["message"];
    assert!(
        message
            .as_str()
            .unwrap()
            .contains("Otherwise ask them yourself")
    );

    client
        .call(3, "permission", told_it_may("live_desktop", "once"))
        .await;
    let stands = client.next().await["result"]["structuredContent"].clone();
    assert_eq!(stands["live_desktop"], "once", "{stands}");
    client.call(4, "query", query_live()).await;
    let answer = client.next().await;
    assert!(served(&answer, "queried"), "{answer}");
    controller.end().await;
}

#[tokio::test]
async fn what_an_agent_needs_is_asked_for_in_one_question_and_only_where_no_yes_stands() {
    let controller = WatchedController::start();
    let mut client = QuestionedClient::open(controller.path.clone(), &controller.standing()).await;
    let both = json!({"needed": ["accounts", "live_desktop"]});
    client.call(2, "permission", both.clone()).await;
    let (question, asked) = client.question().await;
    assert_eq!(
        offered_for_good(&asked),
        ["always_accounts", "always_live_desktop"]
    );
    client
        .reply(
            question,
            json!({"action": "accept", "content": {"always_accounts": true}}),
        )
        .await;
    let mut given = json!({
        "type": "permission",
        "live_desktop": "once",
        "accounts": "always",
        "outcome": "permitted",
        "asked_now": true
    });
    assert_eq!(client.next().await["result"]["structuredContent"], given);
    client.call(3, "permission", both.clone()).await;
    given["asked_now"] = json!(false);
    assert_eq!(client.next().await["result"]["structuredContent"], given);

    // Taken back, one of them is asked for alone.
    client
        .call(
            4,
            "permission",
            json!({"taken_back": ["live_desktop"], "needed": ["accounts", "live_desktop"]}),
        )
        .await;
    let (_, asked) = client.question().await;
    assert_eq!(offered_for_good(&asked), ["always_live_desktop"]);
    controller.end().await;
}

/// The person takes a yes back while the app asks them for something else that
/// the call which reported it needs.
#[tokio::test]
async fn a_yes_taken_back_while_its_report_waits_is_neither_told_nor_asked_for() {
    let mut told = told_it_may("live_desktop", "once");
    told["needed"] = json!(["accounts"]);
    let taken_back = json!({"taken_back": ["live_desktop"]});
    let stands = json!({
        "type": "permission",
        "live_desktop": "ask",
        "accounts": "once",
        "outcome": "declined",
        "asked_now": true
    });

    let controller = WatchedController::start();
    let mut client = QuestionedClient::open(controller.path.clone(), &controller.standing()).await;
    client.call(2, "permission", told.clone()).await;
    let (question, _) = client.question().await;
    client.call(3, "permission", taken_back.clone()).await;
    assert_eq!(client.next().await["id"], 3);
    client.reply(question, json!({"action": "accept"})).await;
    let answer = client.next().await;
    assert_eq!(told_what_stands(&answer["result"]), stands, "{answer}");
    controller.end().await;

    let controller = WatchedController::start();
    let mut client = QuestionedClient::connect(controller.path.clone(), &controller.standing());
    let asked = client.modern(1, "permission", told.clone(), None).await;
    client.modern(2, "permission", taken_back, None).await;
    let accept = json!({"accounts": {"action": "accept"}});
    let answer = client
        .modern(3, "permission", told, Some((&asked, accept)))
        .await;
    assert_eq!(told_what_stands(&answer), stands, "{answer}");
    controller.end().await;
}

#[tokio::test]
async fn a_request_waiting_as_the_desktop_is_taken_back_is_refused_unasked() {
    let controller = WatchedController::start();
    let mut client = QuestionedClient::open(controller.path.clone(), &controller.standing()).await;
    client
        .call(2, "permission", json!({"needed": ["accounts"]}))
        .await;
    let (question, _) = client.question().await;
    client.call(3, "query", query_live()).await;
    client
        .call(4, "permission", json!({"taken_back": ["live_desktop"]}))
        .await;
    assert_eq!(client.next().await["id"], 4);
    client.reply(question, json!({"action": "accept"})).await;
    let answers = [client.next().await, client.next().await];
    let query = answers.iter().find(|answer| answer["id"] == 3);
    let query = query.unwrap_or_else(|| panic!("{answers:?}"));
    assert!(needs_permission(&query["result"]), "{query}");
    assert_eq!(controller.live.touched(), controller.touched_at_start);

    // One sent since is asked for.
    client.call(5, "query", query_live()).await;
    client.question().await;
    controller.end().await;
}

#[tokio::test]
async fn a_client_that_cannot_ask_has_a_needed_permission_left_to_the_conversation() {
    let controller = WatchedController::start();
    let mut session = AskingSession::start(controller.path.clone(), &controller.standing()).await;
    let needed = session
        .call("permission", json!({"needed": ["accounts"]}))
        .await;
    assert_eq!(
        told_what_stands(&needed),
        json!({
            "type": "permission",
            "live_desktop": "ask",
            "accounts": "ask",
            "outcome": "ask_in_conversation",
            "asked_now": false
        })
    );
    controller.end().await;
}

#[tokio::test]
async fn a_call_that_ends_takes_its_question_with_it() {
    let controller = WatchedController::start();
    let mut client = QuestionedClient::open(controller.path.clone(), &controller.standing()).await;
    client.call(2, "query", query_live()).await;
    let (question, _) = client.question().await;
    client
        .send(json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":2}}))
        .await;
    let withdrawn = client.next().await;
    assert_eq!(withdrawn["method"], "notifications/cancelled");
    assert_eq!(withdrawn["params"]["requestId"], question);
    // An answer that crossed with it gives nothing.
    client.reply(question, json!({"action": "accept"})).await;
    client.call(3, "permission", json!({})).await;
    let stands = client.next().await["result"]["structuredContent"].clone();
    assert_eq!(stands["live_desktop"], "ask");

    // A Stop does the same for an Act on what was seen while a yes stood.
    client.call(5, "observe", observe_live()).await;
    let (question, _) = client.question().await;
    client.reply(question, json!({"action": "accept"})).await;
    let seen = client.next().await["result"].clone();
    client
        .call(6, "permission", json!({"taken_back": ["live_desktop"]}))
        .await;
    client.next().await;
    let touched = controller.live.touched();
    client
        .call(
            7,
            "act",
            json!({
                "observation_id": seen["structuredContent"]["observation"]["id"],
                "actions": [{"type": "key_chord", "keys": ["Return"]}],
                "verification": []
            }),
        )
        .await;
    let (question, _) = client.question().await;
    client.call(8, "stop", json!({})).await;
    let messages = [
        client.next().await,
        client.next().await,
        client.next().await,
    ];
    assert!(
        messages
            .iter()
            .any(|message| message["params"]["requestId"] == question),
        "{messages:?}"
    );
    let act = messages.iter().find(|message| message["id"] == 7).unwrap();
    assert_eq!(
        act["result"]["structuredContent"]["error"]["code"], "cancelled",
        "{act}"
    );
    assert!(messages.iter().any(|message| message["id"] == 8));
    assert_eq!(controller.live.touched(), touched, "it was worked on");
    controller.end().await;
}

#[tokio::test]
async fn a_yes_that_comes_straight_behind_a_stop_allows_nothing() {
    let controller = WatchedController::start();
    let standing = controller.standing();
    let mut client = QuestionedClient::open(controller.path.clone(), &standing).await;
    client.call(2, "observe", observe_live()).await;
    let (question, _) = client.question().await;
    client.reply(question, json!({"action": "accept"})).await;
    let seen = client.next().await["result"].clone();
    client
        .call(3, "permission", json!({"taken_back": ["live_desktop"]}))
        .await;
    client.next().await;
    let touched = controller.live.touched();
    let act = json!({
        "observation_id": seen["structuredContent"]["observation"]["id"],
        "actions": [{"type": "key_chord", "keys": ["Return"]}],
        "verification": []
    });
    client.call(4, "act", act).await;
    let (question, _) = client.question().await;

    // Both lines are there to be read before the act can take its question
    // back.
    let stop = json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{
        "name": "stop", "arguments": {}
    }});
    let always = json!({"always_live_desktop": true});
    let accept = json!({"jsonrpc":"2.0","id":question,"result":{
        "action": "accept", "content": always
    }});
    client
        .writer
        .write_all(format!("{stop}\n{accept}\n").as_bytes())
        .await
        .unwrap();
    client.call(6, "permission", json!({})).await;
    let mut answers = std::collections::BTreeMap::new();
    while answers.len() < 3 {
        let message = client.next().await;
        if let Some(id) = message["id"].as_u64() {
            answers.insert(id, message["result"]["structuredContent"].clone());
        }
    }
    assert_eq!(answers[&4]["error"]["code"], "cancelled", "{answers:?}");
    assert_eq!(answers[&6]["live_desktop"], "ask", "{answers:?}");
    assert!(!standing.exists(), "it was kept for good");
    assert_eq!(controller.live.touched(), touched, "it was worked on");
    controller.end().await;
}

#[tokio::test]
async fn an_earlier_answer_in_a_call_is_told_though_a_later_question_fails() {
    let mut told = told_it_may("live_desktop", "always");
    told["needed"] = json!(["accounts"]);
    let stands = json!({
        "type": "permission",
        "live_desktop": "always",
        "accounts": "ask",
        "outcome": "ask_in_conversation",
        "asked_now": false
    });
    let controller = WatchedController::start();
    let mut client = QuestionedClient::open(controller.path.clone(), &controller.standing()).await;
    client.call(2, "permission", told.clone()).await;
    let (question, _) = client.question().await;
    client
        .send(json!({"jsonrpc":"2.0","id":question,"error":{"code":-32601,"message":"no"}}))
        .await;
    assert_eq!(told_what_stands(&client.next().await["result"]), stands);
    controller.end().await;

    let controller = WatchedController::start();
    let mut client = QuestionedClient::connect(controller.path.clone(), &controller.standing());
    let asked = client.modern(1, "permission", told.clone(), None).await;
    let unusable = json!({"accounts": {"action": "unheard of"}});
    let failed = client
        .modern(3, "permission", told, Some((&asked, unusable)))
        .await;
    assert_eq!(told_what_stands(&failed), stands);
    controller.end().await;
}

#[tokio::test]
async fn under_2026_07_28_the_question_comes_as_the_result_and_the_call_made_again_is_served() {
    let controller = WatchedController::start();
    let mut client = QuestionedClient::connect(controller.path.clone(), &controller.standing());

    let asked = client.modern(1, "query", query_live(), None).await;
    assert_eq!(asked["resultType"], "input_required", "{asked}");
    let request = &asked["inputRequests"]["live_desktop"];
    assert_eq!(request["method"], "elicitation/create");
    assert!(
        request["params"]["requestedSchema"]
            .get("required")
            .is_none()
    );
    // A reply to some other question is no reply to this one.
    let other = json!({"accounts": {"action": "accept"}});
    let mut asked = client
        .modern(2, "query", query_live(), Some((&asked, other)))
        .await;
    for (id, action, words) in [
        (3, "cancel", "without an answer"),
        (4, "decline", "the answer was no"),
    ] {
        let reply = json!({"live_desktop": {"action": action}});
        let refused = client
            .modern(id, "query", query_live(), Some((&asked, reply)))
            .await;
        assert_eq!(refused["resultType"], "complete");
        assert!(needs_permission(&refused));
        let message = &refused["structuredContent"]["error"]["message"];
        assert!(message.as_str().unwrap().contains(words), "{message}");
        if action == "cancel" {
            asked = client.modern(30, "query", query_live(), None).await;
        }
    }
    let refused = client.modern(5, "query", query_live(), None).await;
    assert!(needs_permission(&refused), "asked again after a no");
    assert_eq!(
        controller.live.touched(),
        controller.touched_at_start,
        "it was looked at"
    );

    let needed = json!({"taken_back": ["live_desktop"], "needed": ["live_desktop", "accounts"]});
    let asked = client.modern(6, "permission", needed.clone(), None).await;
    assert!(asked["inputRequests"]["live_desktop_and_accounts"].is_object());
    let given = client
        .modern(
            7,
            "permission",
            needed,
            Some((
                &asked,
                json!({"live_desktop_and_accounts": {"action": "accept"}}),
            )),
        )
        .await;
    assert_eq!(
        given["structuredContent"],
        json!({
            "type": "permission",
            "live_desktop": "once",
            "accounts": "once",
            "outcome": "permitted",
            "asked_now": true
        })
    );
    let seen = client.modern(8, "observe", observe_live(), None).await;
    assert_eq!(seen["content"][1]["type"], "image", "{seen}");
    controller.end().await;
}

#[tokio::test]
async fn a_yes_for_good_the_app_brings_that_cannot_be_kept_is_told_with_the_result() {
    let controller = WatchedController::start();
    // A file where the directory would be made.
    let standing = controller.standing();
    fs::write(&standing, "").unwrap();
    let mut client = QuestionedClient::open(controller.path.clone(), &standing).await;
    client.call(2, "query", query_live()).await;
    let (question, _) = client.question().await;
    client
        .reply(
            question,
            json!({"action": "accept", "content": {"always_live_desktop": true}}),
        )
        .await;
    let queried = client.next().await["result"].clone();
    assert_eq!(queried["structuredContent"]["type"], "queried", "{queried}");
    let limitation = queried["structuredContent"]["permission_limitation"]
        .as_str()
        .unwrap();
    assert!(limitation.contains(standing.to_str().unwrap()));
    let text = queried["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("permission_limitation"), "{text}");
    controller.end().await;
}

#[tokio::test]
async fn under_2026_07_28_a_stop_while_the_person_is_asked_withdraws_the_act() {
    let controller = WatchedController::start();
    let mut client = QuestionedClient::connect(controller.path.clone(), &controller.standing());
    let accept = json!({"live_desktop": {"action": "accept"}});
    let asked = client.modern(1, "observe", observe_live(), None).await;
    let seen = client
        .modern(2, "observe", observe_live(), Some((&asked, accept.clone())))
        .await;
    let ask = json!({"taken_back": ["live_desktop"]});
    client.modern(3, "permission", ask, None).await;
    let act = json!({
        "observation_id": seen["structuredContent"]["observation"]["id"],
        "actions": [{"type": "key_chord", "keys": ["Return"]}],
        "verification": []
    });

    let asked = client.modern(4, "act", act.clone(), None).await;
    client.modern(5, "stop", json!({}), None).await;
    let touched = controller.live.touched();
    // It stays withdrawn where the client sends the same reply twice.
    for (id, words) in [(6, "yes to Waldo's question"), (7, "already taken")] {
        let withdrawn = client
            .modern(id, "act", act.clone(), Some((&asked, accept.clone())))
            .await;
        let error = &withdrawn["structuredContent"]["error"];
        assert_eq!(error["code"], "cancelled", "{withdrawn}");
        assert!(
            error["message"].as_str().unwrap().contains(words),
            "{withdrawn}"
        );
    }
    assert_eq!(controller.live.touched(), touched, "it was worked on");

    // The question went with the act, so the yes to it lets nothing in, and
    // a no holds.
    let asked = client.modern(8, "act", act.clone(), None).await;
    assert_eq!(asked["resultType"], "input_required", "{asked}");
    client.modern(9, "stop", json!({}), None).await;
    let decline = json!({"live_desktop": {"action": "decline"}});
    client
        .modern(10, "act", act.clone(), Some((&asked, decline)))
        .await;
    let refused = client.modern(11, "act", act, None).await;
    assert!(needs_permission(&refused), "asked again after a no");
    controller.end().await;
}

#[tokio::test]
async fn under_2026_07_28_a_reply_sent_twice_runs_its_act_once_and_records_nothing_more() {
    let controller = WatchedController::start();
    let mut client = QuestionedClient::connect(controller.path.clone(), &controller.standing());
    let accept = json!({"live_desktop": {"action": "accept"}});
    let asked = client.modern(1, "observe", observe_live(), None).await;
    let seen = client
        .modern(2, "observe", observe_live(), Some((&asked, accept.clone())))
        .await;
    let ask = json!({"taken_back": ["live_desktop"]});
    client.modern(3, "permission", ask.clone(), None).await;
    let act = json!({
        "observation_id": seen["structuredContent"]["observation"]["id"],
        "actions": [{"type": "key_chord", "keys": ["Return"]}],
        "verification": []
    });

    let asked = client.modern(4, "act", act.clone(), None).await;
    let acted = client
        .modern(5, "act", act.clone(), Some((&asked, accept.clone())))
        .await;
    assert_pressed(&acted);
    let touched = controller.live.touched();
    let repeated = client.modern(6, "act", act, Some((&asked, accept))).await;
    let error = &repeated["structuredContent"]["error"];
    assert_eq!(error["code"], "cancelled", "{repeated}");
    assert_eq!(error["retryable"], false, "{repeated}");
    assert_eq!(controller.live.touched(), touched, "it was done twice");

    // What a call reported is not reported again by its second copy, since the
    // person may have taken it back meanwhile. Nor are they asked for it.
    let mut told = told_it_may("live_desktop", "once");
    told["needed"] = json!(["accounts"]);
    let accept = json!({"accounts": {"action": "accept"}});
    client.modern(6, "permission", ask.clone(), None).await;
    let asked = client.modern(7, "permission", told.clone(), None).await;
    let again = Some((&asked, accept.clone()));
    let given = client.modern(8, "permission", told.clone(), again).await;
    assert_eq!(given["structuredContent"]["live_desktop"], "once");
    client.modern(9, "permission", ask, None).await;
    let again = Some((&asked, accept));
    let repeated = client.modern(10, "permission", told, again).await;
    assert_eq!(
        told_what_stands(&repeated),
        json!({
            "type": "permission",
            "live_desktop": "ask",
            "accounts": "once",
            "outcome": "declined",
            "asked_now": false
        })
    );
    controller.end().await;
}

#[tokio::test]
async fn a_no_is_still_told_where_the_app_then_fails_to_ask_for_the_rest() {
    let controller = WatchedController::start();
    let mut client = QuestionedClient::open(controller.path.clone(), &controller.standing()).await;
    client.call(2, "query", query_live()).await;
    let (question, _) = client.question().await;
    client.reply(question, json!({"action": "decline"})).await;
    client.next().await;

    let both = json!({"needed": ["live_desktop", "accounts"]});
    client.call(3, "permission", both).await;
    let (question, asked) = client.question().await;
    assert_eq!(offered_for_good(&asked), ["always_accounts"]);
    client
        .send(json!({"jsonrpc":"2.0","id":question,"error":{"code":-32601,"message":"no"}}))
        .await;
    assert_eq!(
        told_what_stands(&client.next().await["result"]),
        json!({
            "type": "permission",
            "live_desktop": "declined",
            "accounts": "ask",
            "outcome": "ask_in_conversation",
            "asked_now": false
        })
    );
    controller.end().await;
}

/// Telling an agent to stop is about what it is doing. An always was given for
/// every agent and every session, and only the person's word that agents may no
/// longer use something ends it.
#[tokio::test]
async fn an_always_outlasts_a_stop_and_a_yes_for_once_does_not() {
    let controller = WatchedController::start();
    let standing = controller.standing();
    let mut client = QuestionedClient::open(controller.path.clone(), &standing).await;
    let stop = json!({"told_to_stop": ["live_desktop", "accounts"]});
    client
        .call(2, "permission", told_it_may("live_desktop", "always"))
        .await;
    client.next().await;
    client
        .call(3, "permission", told_it_may("accounts", "once"))
        .await;
    client.next().await;
    client.call(4, "permission", stop.clone()).await;
    assert_eq!(
        client.next().await["result"]["structuredContent"],
        json!({"type": "permission", "live_desktop": "always", "accounts": "ask"})
    );

    // This agent, the next session and every other go ahead unasked.
    let mut next = QuestionedClient::open(controller.path.clone(), &standing).await;
    for client in [&mut client, &mut next] {
        client.call(5, "query", query_live()).await;
        let answer = client.next().await;
        assert!(served(&answer, "queried"), "{answer}");
    }

    // Taken back, it is over for all of them.
    client
        .call(6, "permission", json!({"taken_back": ["live_desktop"]}))
        .await;
    assert_eq!(
        client.next().await["result"]["structuredContent"]["live_desktop"],
        "ask"
    );
    for client in [&mut client, &mut next] {
        client.call(7, "query", query_live()).await;
        let (question, _) = client.question().await;
        client.reply(question, json!({"action": "decline"})).await;
        assert!(needs_permission(&client.next().await["result"]));
    }

    // A no is no yes to be ended: a stop does not have the app ask again.
    client.call(8, "permission", stop).await;
    assert_eq!(
        client.next().await["result"]["structuredContent"]["live_desktop"],
        "declined"
    );
    client.call(9, "query", query_live()).await;
    assert!(needs_permission(&client.next().await["result"]));
    controller.end().await;
}

/// What waits as the person tells the agent to stop goes by that, as it does by
/// a yes taken back.
#[tokio::test]
async fn a_request_waiting_as_the_agent_is_told_to_stop_is_refused_unless_always_stands() {
    for (term, goes_on) in [("once", false), ("always", true)] {
        let controller = WatchedController::start();
        let mut client =
            QuestionedClient::open(controller.path.clone(), &controller.standing()).await;
        let mut told = told_it_may("live_desktop", term);
        told["needed"] = json!(["accounts"]);
        client.call(2, "permission", told).await;
        let (question, _) = client.question().await;
        client
            .call(3, "permission", json!({"told_to_stop": ["live_desktop"]}))
            .await;
        assert_eq!(client.next().await["id"], 3);
        client.reply(question, json!({"action": "accept"})).await;
        let answer = client.next().await;
        assert_eq!(
            told_what_stands(&answer["result"])["outcome"],
            if goes_on { "permitted" } else { "declined" },
            "{answer}"
        );
        controller.end().await;
    }
}

/// The Codex CLI offers "Always allow" for a question with no field that asks for
/// it in `_meta`, keeps nothing itself, and says in the reply that the person
/// picked it.
#[tokio::test]
async fn an_always_picked_in_the_codex_clis_prompt_covers_all_it_asked_for_and_lasts() {
    let codex = "codex-mcp-client";
    let both = json!({"needed": ["live_desktop", "accounts"]});
    let picked = json!({"action": "accept", "content": {}, "_meta": {"persist": "always"}});
    let plain = json!({"action": "accept", "content": {}});
    for (reply, stands) in [(plain, "once"), (picked, "always")] {
        let controller = WatchedController::start();
        let standing = controller.standing();
        let mut client = QuestionedClient::open_as(codex, controller.path.clone(), &standing).await;
        client.call(2, "permission", both.clone()).await;
        let (question, asked) = client.question().await;
        assert!(offered_for_good(&asked).is_empty(), "{asked}");
        assert_eq!(asked["_meta"], json!({"persist": "always"}), "{asked}");
        assert!(asked["message"].as_str().unwrap().contains("for both"));
        client.reply(question, reply.clone()).await;
        let mut given = json!({
            "type": "permission",
            "live_desktop": stands,
            "accounts": stands,
            "outcome": "permitted",
            "asked_now": true
        });
        assert_eq!(client.next().await["result"]["structuredContent"], given);
        controller.end().await;

        let controller = WatchedController::start();
        let mut client = QuestionedClient::connect(controller.path.clone(), &controller.standing());
        client.name = codex;
        let asked = client.modern(1, "permission", both.clone(), None).await;
        let question = &asked["inputRequests"]["live_desktop_and_accounts"]["params"];
        assert_eq!(question["_meta"], json!({"persist": "always"}), "{asked}");
        let replies = json!({"live_desktop_and_accounts": reply});
        let answer = client
            .modern(2, "permission", both.clone(), Some((&asked, replies)))
            .await;
        assert_eq!(answer["structuredContent"], given, "{answer}");

        // The next session goes by what Waldo kept.
        let mut next = QuestionedClient::connect(controller.path.clone(), &controller.standing());
        let answer = next.modern(1, "permission", json!({}), None).await;
        given = json!(if stands == "always" { "always" } else { "ask" });
        assert_eq!(answer["structuredContent"]["live_desktop"], given);
        assert_eq!(answer["structuredContent"]["accounts"], given);
        controller.end().await;
    }
}

/// The Antigravity CLI's prompt offers to allow always and passes a plain yes on,
/// so the agent is given the way to an always to tell the person of, whichever
/// request they were asked for, and once for each question.
#[tokio::test]
async fn a_yes_in_the_antigravity_cli_has_the_agent_say_how_an_always_is_given() {
    let accept = json!({"live_desktop": {"action": "accept"}});
    for (tool, arguments, field) in [
        ("query", query_live(), "permission_message"),
        ("permission", json!({"needed": ["live_desktop"]}), "message"),
    ] {
        for (name, told) in [("antigravity-client", true), ("another-client", false)] {
            let controller = WatchedController::start();
            let mut client =
                QuestionedClient::connect(controller.path.clone(), &controller.standing());
            client.name = name;
            let asked = client.modern(1, tool, arguments.clone(), None).await;
            let again = Some((&asked, accept.clone()));
            let served = client.modern(2, tool, arguments.clone(), again).await;
            let message = served["structuredContent"][field].as_str();
            assert_eq!(message.is_some(), told, "{name}: {served}");
            if let Some(message) = message {
                assert!(message.contains("tell you \"always\""), "{message}");
                let text = served["content"][0]["text"].as_str().unwrap();
                assert!(text.contains(field), "{text}");
            }
            let served = client.modern(3, tool, arguments.clone(), None).await;
            assert!(
                served["structuredContent"].get(field).is_none(),
                "told again: {served}"
            );
            controller.end().await;
        }
    }

    // One who has told the agent "always" has nothing to learn.
    let controller = WatchedController::start();
    let mut client = QuestionedClient::connect(controller.path.clone(), &controller.standing());
    client.name = "antigravity-client";
    let always = told_it_may("live_desktop", "always");
    let served = client.modern(1, "permission", always, None).await;
    assert_eq!(served["structuredContent"]["live_desktop"], "always");
    assert!(served["structuredContent"].get("message").is_none());
    controller.end().await;

    // A yes is told of beside a refusal of something else, and only when it is new.
    for refused_first in [true, false] {
        let controller = WatchedController::start();
        let standing = controller.standing();
        let mut client =
            QuestionedClient::open_as("antigravity-client", controller.path.clone(), &standing)
                .await;
        let mut replies = [("live_desktop", "decline"), ("accounts", "accept")];
        if !refused_first {
            replies.reverse();
        }
        let [(first, reply), (_, second_reply)] = replies;
        client
            .call(2, "permission", json!({"needed": [first]}))
            .await;
        let (question, _) = client.question().await;
        client.reply(question, json!({"action": reply})).await;
        client.next().await;
        let both = json!({"needed": ["live_desktop", "accounts"]});
        client.call(3, "permission", both).await;
        let (question, _) = client.question().await;
        client
            .reply(question, json!({"action": second_reply}))
            .await;
        let answer = client.next().await["result"]["structuredContent"].clone();
        assert_eq!(answer["outcome"], "declined", "{answer}");
        assert_eq!(answer["accounts"], "once", "{answer}");
        let message = answer["message"].as_str().unwrap();
        assert!(message.starts_with("You may not use this"), "{message}");
        assert_eq!(
            message.contains("tell you \"always\""),
            refused_first,
            "{message}"
        );
        controller.end().await;
    }
}
