use std::{
    cell::Cell,
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::PathBuf,
    sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    sync::mpsc,
    sync::{Arc, Mutex},
    time::Duration,
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use nix::sys::stat::{Mode, SFlag, mknod};
use serde_json::json;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::{mpsc as async_mpsc, oneshot},
};
use waldo_action::{ActionExecution, ActionExecutionFailure, ActionExecutor};
use waldo_controller::{BackendCleanup, ExecutionToken};
use waldo_niri::{NiriSnapshot, SessionInspector, UnavailableInspector};
use waldo_protocol::{
    ActResult, Action, ActionRoute, ApplicationFrameState, ApplicationOutcome, ClientId,
    ClientMessage, DesktopSelector, ErrorCode, EvidenceAgreement, HandoverRequest, LogicalPoint,
    LogicalRect, ObserveRequest, OutputId, OutputState, OutputTransform, Predicate, ProtocolError,
    QueryRequest, ReceiptStatus, RequestId, SCHEMA_MAJOR_VERSION, ServerMessage, SourceSelector,
    StopReason, StopRequest, WindowId,
};
use waldo_screencopy::{Capture, CaptureError, ScreenCapturer};
use waldo_service::ControllerService;
use waldo_socket::{ControllerClient, read_message, write_message};

static NEXT_PATH: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy)]
struct FixedInspector;

impl SessionInspector for FixedInspector {
    fn inspect(&self, include_windows: bool) -> Result<NiriSnapshot, waldo_niri::InspectionError> {
        let mut snapshot = NiriSnapshot::unavailable("test session");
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
        snapshot.focused_window = Some(WindowId("41".into()));
        if include_windows {
            snapshot.windows = vec![waldo_protocol::WindowState {
                id: WindowId("41".into()),
                title: Some("test window".into()),
                application_id: Some("waldo-test".into()),
                pid: None,
                logical_size: None,
                logical_bounds: None,
                is_floating: true,
                capture: waldo_protocol::WindowCaptureCapability {
                    available: true,
                    limitation: None,
                },
                focused: true,
                workspace_id: None,
                output_id: Some(OutputId("DP-1".into())),
            }];
        }
        Ok(snapshot)
    }
}

#[derive(Clone, Copy)]
struct FixedCapturer;

impl ScreenCapturer for FixedCapturer {
    fn available(&self) -> bool {
        true
    }

    fn capture_output(&self, _output_name: &str) -> Result<Capture, CaptureError> {
        Ok(Capture {
            png: b"test-png".to_vec(),
            width: 1920,
            height: 1080,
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

/// The crop always differs from the full output, even when nothing moves.
struct DifferentCropCapturer {
    crops: AtomicUsize,
    slow_first_sample: bool,
}

impl ScreenCapturer for DifferentCropCapturer {
    fn available(&self) -> bool {
        true
    }

    fn capture_output(&self, output_name: &str) -> Result<Capture, CaptureError> {
        FixedCapturer.capture_output(output_name)
    }

    fn capture_region(
        &self,
        _output_name: &str,
        _x: i32,
        _y: i32,
        width: i32,
        height: i32,
    ) -> Result<Capture, CaptureError> {
        let index = self.crops.fetch_add(1, Ordering::SeqCst);
        if self.slow_first_sample && index == 2 {
            // The capture action takes two crops before Act samples its
            // result, so this is the first sample, slower than the least
            // settle window.
            std::thread::sleep(Duration::from_millis(1100));
        }
        Ok(Capture {
            png: b"fixed-crop".to_vec(),
            width: width as u32,
            height: height as u32,
            captured_at_unix_ms: index as u64,
        })
    }
}

struct BlockingExecutor {
    started: mpsc::Sender<()>,
    finished: Arc<AtomicBool>,
}

struct ChangedAfterObservationInspector {
    calls: AtomicUsize,
}

#[derive(Clone)]
struct MutableInspector {
    snapshot: Arc<Mutex<NiriSnapshot>>,
}

impl SessionInspector for MutableInspector {
    fn inspect(&self, _include_windows: bool) -> Result<NiriSnapshot, waldo_niri::InspectionError> {
        Ok(self.snapshot.lock().unwrap().clone())
    }
}

impl SessionInspector for ChangedAfterObservationInspector {
    fn inspect(&self, include_windows: bool) -> Result<NiriSnapshot, waldo_niri::InspectionError> {
        let mut snapshot = FixedInspector.inspect(include_windows)?;
        if self.calls.fetch_add(1, Ordering::SeqCst) >= 2 {
            snapshot.outputs[0].logical_bounds.origin.x = 100.0;
        }
        Ok(snapshot)
    }
}

struct FailingFinalCapturer {
    calls: AtomicUsize,
}

struct SettlingFrameCapturer {
    calls: AtomicUsize,
}

struct CursorOnlyCapturer {
    composite_calls: AtomicUsize,
}

struct ApplicationChangeCapturer {
    application_calls: AtomicUsize,
}

struct ContinuousApplicationCapturer {
    calls: AtomicUsize,
}

struct ContinuationCapturer {
    calls: AtomicUsize,
}

struct CountingCapturer {
    calls: Arc<AtomicUsize>,
}

struct RegionRecordingCapturer {
    regions: Arc<Mutex<Vec<RecordedRegion>>>,
}

#[derive(Debug, PartialEq)]
struct RecordedRegion {
    output: String,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

impl ScreenCapturer for RegionRecordingCapturer {
    fn available(&self) -> bool {
        true
    }

    fn capture_output(&self, _output_name: &str) -> Result<Capture, CaptureError> {
        panic!("floating-window observation must use a region capture")
    }

    fn capture_region(
        &self,
        output_name: &str,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    ) -> Result<Capture, CaptureError> {
        self.regions.lock().unwrap().push(RecordedRegion {
            output: output_name.into(),
            x,
            y,
            width,
            height,
        });
        Ok(Capture {
            png: b"floating-window-marker".to_vec(),
            width: width as u32,
            height: height as u32,
            captured_at_unix_ms: 1,
        })
    }
}

impl ScreenCapturer for CountingCapturer {
    fn available(&self) -> bool {
        true
    }

    fn capture_output(&self, _output_name: &str) -> Result<Capture, CaptureError> {
        let index = self.calls.fetch_add(1, Ordering::SeqCst);
        let mut capture = FixedCapturer.capture_output("fixture")?;
        capture.png = format!("capture {}", index + 1).into_bytes();
        Ok(capture)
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

impl ScreenCapturer for ContinuationCapturer {
    fn available(&self) -> bool {
        true
    }

    fn capture_output(&self, _output_name: &str) -> Result<Capture, CaptureError> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(Capture {
            png: if call == 0 {
                b"seeded-frame-a".to_vec()
            } else {
                b"seeded-frame-b".to_vec()
            },
            width: 1920,
            height: 1080,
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

impl ScreenCapturer for SettlingFrameCapturer {
    fn available(&self) -> bool {
        true
    }

    fn capture_output(&self, _output_name: &str) -> Result<Capture, CaptureError> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(Capture {
            png: match call {
                0 => b"before-action".to_vec(),
                1..=3 => b"transient-frame".to_vec(),
                _ => b"settled-frame".to_vec(),
            },
            width: 1920,
            height: 1080,
            captured_at_unix_ms: call as u64,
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

impl ScreenCapturer for CursorOnlyCapturer {
    fn available(&self) -> bool {
        true
    }

    fn capture_output(&self, _output_name: &str) -> Result<Capture, CaptureError> {
        let call = self.composite_calls.fetch_add(1, Ordering::SeqCst);
        Ok(Capture {
            png: format!("cursor-position-{call}").into_bytes(),
            width: 1920,
            height: 1080,
            captured_at_unix_ms: call as u64,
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

    fn capture_application_output(&self, _output_name: &str) -> Result<Capture, CaptureError> {
        Ok(Capture {
            png: b"unchanged-application".to_vec(),
            width: 1920,
            height: 1080,
            captured_at_unix_ms: 1,
        })
    }
}

impl ScreenCapturer for ApplicationChangeCapturer {
    fn available(&self) -> bool {
        true
    }

    fn capture_output(&self, _output_name: &str) -> Result<Capture, CaptureError> {
        Ok(Capture {
            png: b"cursor-inclusive-frame".to_vec(),
            width: 1920,
            height: 1080,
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

    fn capture_application_output(&self, _output_name: &str) -> Result<Capture, CaptureError> {
        let call = self.application_calls.fetch_add(1, Ordering::SeqCst);
        Ok(Capture {
            png: if call == 0 {
                b"application-before".to_vec()
            } else {
                b"application-after".to_vec()
            },
            width: 1920,
            height: 1080,
            captured_at_unix_ms: call as u64 + 1,
        })
    }
}

impl ScreenCapturer for ContinuousApplicationCapturer {
    fn available(&self) -> bool {
        true
    }

    fn capture_output(&self, _output_name: &str) -> Result<Capture, CaptureError> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(Capture {
            png: format!("application-frame-{call}").into_bytes(),
            width: 1920,
            height: 1080,
            captured_at_unix_ms: call as u64,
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

impl ScreenCapturer for FailingFinalCapturer {
    fn available(&self) -> bool {
        true
    }

    fn capture_output(&self, output_name: &str) -> Result<Capture, CaptureError> {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 4 {
            Err(CaptureError::CompositorFailed)
        } else {
            FixedCapturer.capture_output(output_name)
        }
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

#[derive(Clone, Copy)]
struct SuccessfulExecutor;

/// Holds each action until the test lets it finish, so a batch completes at
/// a moment the test chooses.
struct GatedExecutor {
    started: mpsc::Sender<()>,
    proceed: Mutex<mpsc::Receiver<()>>,
}

struct ReleaseTrackingExecutor {
    releases: Arc<AtomicUsize>,
}

struct SideEffectTrackingExecutor {
    dispatches: Arc<AtomicUsize>,
    releases: Arc<AtomicUsize>,
}

struct RecordingPointerExecutor {
    actions: Arc<Mutex<Vec<Action>>>,
}

impl ActionExecutor for SuccessfulExecutor {
    fn execute(
        &self,
        _action: &Action,
        _cancellation: &ExecutionToken,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        Ok(ActionRoute::Screencopy.into())
    }
}

impl ActionExecutor for ReleaseTrackingExecutor {
    fn execute(
        &self,
        _action: &Action,
        _cancellation: &ExecutionToken,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        Ok(ActionRoute::Screencopy.into())
    }

    fn release_all(&self) -> Option<String> {
        self.releases.fetch_add(1, Ordering::SeqCst);
        None
    }
}

impl ActionExecutor for SideEffectTrackingExecutor {
    fn execute(
        &self,
        _action: &Action,
        _cancellation: &ExecutionToken,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        self.dispatches.fetch_add(1, Ordering::SeqCst);
        Ok(ActionRoute::NiriIpc.into())
    }

    fn release_all(&self) -> Option<String> {
        self.releases.fetch_add(1, Ordering::SeqCst);
        None
    }
}

impl ActionExecutor for RecordingPointerExecutor {
    fn execute(
        &self,
        action: &Action,
        _cancellation: &ExecutionToken,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        self.actions.lock().unwrap().push(action.clone());
        Ok(ActionRoute::VirtualPointer.into())
    }

    fn supports(&self, route: ActionRoute) -> bool {
        route == ActionRoute::VirtualPointer
    }
}

impl ActionExecutor for GatedExecutor {
    fn execute(
        &self,
        _action: &Action,
        _cancellation: &ExecutionToken,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        let _ = self.started.send(());
        let _ = self.proceed.lock().unwrap().recv();
        Ok(ActionRoute::Screencopy.into())
    }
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
            retryable: true,
            ..ProtocolError::cancelled("cancelled by test Stop request")
        }))
    }
}

fn bind_test_service(path: &PathBuf) -> ControllerService {
    ControllerService::bind_with_inspector(
        path,
        Duration::from_secs(30),
        Arc::new(UnavailableInspector::new("test session")),
    )
    .unwrap()
}

fn test_socket() -> PathBuf {
    std::env::temp_dir()
        .join(format!(
            "waldo-service-test-{}-{}",
            std::process::id(),
            NEXT_PATH.fetch_add(1, Ordering::Relaxed)
        ))
        .join("controller.sock")
}

async fn connect_and_start_blocking_act(
    path: &PathBuf,
    client_name: &str,
) -> tokio::net::UnixStream {
    start_act(path, client_name, |_| {
        vec![Action::KeyChord {
            keys: vec!["Return".into()],
        }]
    })
    .await
}

async fn start_act(
    path: &PathBuf,
    client_name: &str,
    actions: impl FnOnce(waldo_protocol::ObservationId) -> Vec<Action>,
) -> tokio::net::UnixStream {
    start_act_verified(path, client_name, actions, |_| Vec::new()).await
}

/// Observes the test output, then asks to act on that observation with
/// `actions` and `verification`, each given the observation, and returns
/// the stream the result will come on.
async fn start_act_verified(
    path: &PathBuf,
    client_name: &str,
    actions: impl FnOnce(waldo_protocol::ObservationId) -> Vec<Action>,
    verification: impl FnOnce(waldo_protocol::ObservationId) -> Vec<Predicate>,
) -> tokio::net::UnixStream {
    let mut stream = tokio::net::UnixStream::connect(path).await.unwrap();
    write_message(
        &mut stream,
        &ClientMessage::Hello {
            request_id: RequestId::new(1),
            schema_major: SCHEMA_MAJOR_VERSION,
            client_id: ClientId::new(client_name).unwrap(),
        },
    )
    .await
    .unwrap();
    let _: ServerMessage = read_message(&mut stream).await.unwrap();
    write_message(
        &mut stream,
        &ClientMessage::Observe {
            request_id: RequestId::new(2),
            request: ObserveRequest {
                source: SourceSelector::Output {
                    output_id: OutputId("DP-1".into()),
                },
                continue_from: None,
                include_accessibility: false,
                accessibility_window: None,
                desktop: Some(DesktopSelector::Live {}),
            },
        },
    )
    .await
    .unwrap();
    let observed: ServerMessage = read_message(&mut stream).await.unwrap();
    let ServerMessage::Observed { observation, .. } = observed else {
        panic!("test observation failed")
    };
    write_message(
        &mut stream,
        &ClientMessage::Act {
            request_id: RequestId::new(3),
            request: waldo_protocol::ActRequest {
                observation_id: observation.id,
                actions: actions(observation.id),
                verification: verification(observation.id),
            },
        },
    )
    .await
    .unwrap();
    stream
}

#[tokio::test]
async fn socket_rejects_the_pre_desktop_schema_during_hello() {
    let path = test_socket();
    let service = ControllerService::bind_with_inspector(
        &path,
        Duration::from_secs(30),
        Arc::new(FixedInspector),
    )
    .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let mut stream = tokio::net::UnixStream::connect(&path).await.unwrap();
    let request_id = RequestId::new(1);
    let legacy_major = 2;
    write_message(
        &mut stream,
        &ClientMessage::Hello {
            request_id,
            schema_major: legacy_major,
            client_id: ClientId::new("pre-desktop-peer").unwrap(),
        },
    )
    .await
    .unwrap();
    let reply: ServerMessage = read_message(&mut stream).await.unwrap();
    assert_eq!(
        reply,
        ServerMessage::Error {
            request_id: Some(request_id),
            error: ProtocolError::incompatible_schema(SCHEMA_MAJOR_VERSION, legacy_major),
        }
    );
    assert_eq!(stream.read(&mut [0]).await.unwrap(), 0);

    shutdown_tx.send(()).unwrap();
    task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn private_socket_accepts_a_query_from_the_current_user() {
    let path = test_socket();
    let service = bind_test_service(&path);
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));

    let mut client = ControllerClient::connect(&path, ClientId::new("test-cli").unwrap())
        .await
        .unwrap();
    let response = client
        .request(&ClientMessage::Query {
            request_id: RequestId::new(2),
            request: QueryRequest {
                include_windows: false,
                desktop: Some(DesktopSelector::Live {}),
            },
        })
        .await
        .unwrap();

    assert!(matches!(response, ServerMessage::Queried { .. }));
    drop(client);
    shutdown_tx.send(()).unwrap();
    task.await.unwrap().unwrap();
    assert!(!path.exists());
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn recoverably_framed_invalid_requests_keep_the_connection_and_lease_unchanged() {
    let path = test_socket();
    let dispatches = Arc::new(AtomicUsize::new(0));
    let releases = Arc::new(AtomicUsize::new(0));
    let service = ControllerService::bind_with_all_backends(
        &path,
        Duration::from_secs(30),
        Arc::new(FixedInspector),
        Arc::new(FixedCapturer),
        Arc::new(SideEffectTrackingExecutor {
            dispatches: Arc::clone(&dispatches),
            releases: Arc::clone(&releases),
        }),
    )
    .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let mut stream = tokio::net::UnixStream::connect(&path).await.unwrap();
    write_message(
        &mut stream,
        &ClientMessage::Hello {
            request_id: RequestId::new(1),
            schema_major: SCHEMA_MAJOR_VERSION,
            client_id: ClientId::new("invalid-request-test").unwrap(),
        },
    )
    .await
    .unwrap();
    let connected: ServerMessage = read_message(&mut stream).await.unwrap();
    let ServerMessage::Connected { connection_id, .. } = connected else {
        panic!("test connection failed")
    };

    let invalid_documents = [
        json!({
            "type": "query",
            "request_id": 10,
            "request": {"include_windows": false, "unknown": true}
        }),
        json!({
            "type": "act",
            "request_id": 11,
            "request": {
                "observation_id": 1,
                "actions": [{"type": "future_action"}],
                "verification": []
            }
        }),
        json!({
            "type": "query",
            "request_id": 12,
            "request": {"include_windows": "not-a-boolean"}
        }),
        json!({
            "type": "query",
            "request_id": 9,
            "request": {
                "include_windows": false,
                "desktop": {"type": "live", "desktop_id": 4}
            }
        }),
    ];
    for (expected_id, document) in [10, 11, 12, 9].into_iter().zip(invalid_documents) {
        write_message(&mut stream, &document).await.unwrap();
        assert!(matches!(
            read_message(&mut stream).await.unwrap(),
            ServerMessage::Error {
                request_id: Some(request_id),
                error: ProtocolError {
                    code: ErrorCode::InvalidRequest,
                    retryable: false,
                    ..
                }
            } if request_id == RequestId::new(expected_id)
        ));
    }

    write_message(
        &mut stream,
        &ClientMessage::Query {
            request_id: RequestId::new(13),
            request: QueryRequest {
                include_windows: false,
                desktop: Some(DesktopSelector::Live {}),
            },
        },
    )
    .await
    .unwrap();
    let query: ServerMessage = read_message(&mut stream).await.unwrap();
    let ServerMessage::Queried { result, .. } = query else {
        panic!("connection was not usable after invalid requests")
    };
    assert_eq!(result.driving_session, None);
    assert_eq!(dispatches.load(Ordering::SeqCst), 0);
    assert_eq!(releases.load(Ordering::SeqCst), 0);

    write_message(
        &mut stream,
        &ClientMessage::Observe {
            request_id: RequestId::new(14),
            request: ObserveRequest {
                source: SourceSelector::Output {
                    output_id: OutputId("DP-1".into()),
                },
                continue_from: None,
                include_accessibility: false,
                accessibility_window: None,
                desktop: Some(DesktopSelector::Live {}),
            },
        },
    )
    .await
    .unwrap();
    let observed: ServerMessage = read_message(&mut stream).await.unwrap();
    let ServerMessage::Observed { observation, .. } = observed else {
        panic!("follow-up observation failed")
    };
    write_message(
        &mut stream,
        &ClientMessage::Act {
            request_id: RequestId::new(15),
            request: waldo_protocol::ActRequest {
                observation_id: observation.id,
                actions: vec![Action::Capture {
                    source: observation.source,
                }],
                verification: Vec::new(),
            },
        },
    )
    .await
    .unwrap();
    let acted: ServerMessage = read_message(&mut stream).await.unwrap();
    let ServerMessage::Acted { result, .. } = acted else {
        panic!("valid Act failed")
    };
    let driving_session = result.driving_session;

    write_message(
        &mut stream,
        &json!({
            "type": "stop",
            "request_id": 16,
            "request": {"unexpected": "must not release"}
        }),
    )
    .await
    .unwrap();
    let invalid_stop: ServerMessage = read_message(&mut stream).await.unwrap();
    assert!(matches!(
        invalid_stop,
        ServerMessage::Error {
            error: ProtocolError {
                code: ErrorCode::InvalidRequest,
                ..
            },
            ..
        }
    ));
    write_message(
        &mut stream,
        &ClientMessage::Query {
            request_id: RequestId::new(17),
            request: QueryRequest {
                include_windows: false,
                desktop: Some(DesktopSelector::Live {}),
            },
        },
    )
    .await
    .unwrap();
    let query: ServerMessage = read_message(&mut stream).await.unwrap();
    let ServerMessage::Queried { result, .. } = query else {
        panic!("post-error Query failed")
    };
    assert_eq!(result.driving_session, Some(driving_session));
    assert_eq!(result.driving_connection, Some(connection_id));
    assert_eq!(dispatches.load(Ordering::SeqCst), 0);
    assert_eq!(releases.load(Ordering::SeqCst), 0);

    write_message(
        &mut stream,
        &ClientMessage::Stop {
            request_id: RequestId::new(18),
            request: StopRequest::default(),
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        read_message(&mut stream).await.unwrap(),
        ServerMessage::Stopped { .. }
    ));
    assert_eq!(releases.load(Ordering::SeqCst), 1);

    drop(stream);
    shutdown_tx.send(()).unwrap();
    task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn invalid_request_does_not_cancel_an_active_batch() {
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
    let task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let mut stream = connect_and_start_blocking_act(&path, "invalid-during-act-test").await;
    tokio::task::spawn_blocking(move || started_rx.recv_timeout(Duration::from_secs(30)))
        .await
        .unwrap()
        .unwrap();

    write_message(
        &mut stream,
        &json!({
            "type": "handover",
            "request_id": 4,
            "request": {"target": "not-a-connection"}
        }),
    )
    .await
    .unwrap();
    let invalid: ServerMessage = read_message(&mut stream).await.unwrap();
    assert!(matches!(
        invalid,
        ServerMessage::Error {
            error: ProtocolError {
                code: ErrorCode::InvalidRequest,
                ..
            },
            ..
        }
    ));
    assert!(!finished.load(Ordering::Acquire));

    write_message(
        &mut stream,
        &ClientMessage::Stop {
            request_id: RequestId::new(5),
            request: StopRequest::default(),
        },
    )
    .await
    .unwrap();
    let first: ServerMessage = read_message(&mut stream).await.unwrap();
    let second: ServerMessage = read_message(&mut stream).await.unwrap();
    assert!(
        [first, second]
            .iter()
            .any(|response| matches!(response, ServerMessage::Stopped { .. }))
    );
    assert!(finished.load(Ordering::Acquire));

    drop(stream);
    shutdown_tx.send(()).unwrap();
    task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn continued_observation_reports_real_frame_continuity_and_rejects_other_sources() {
    let path = test_socket();
    let service = ControllerService::bind_with_all_backends(
        &path,
        Duration::from_secs(30),
        Arc::new(FixedInspector),
        Arc::new(ContinuationCapturer {
            calls: AtomicUsize::new(0),
        }),
        Arc::new(SuccessfulExecutor),
    )
    .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let mut client = ControllerClient::connect(&path, ClientId::new("continuation-test").unwrap())
        .await
        .unwrap();
    let source = SourceSelector::Output {
        output_id: OutputId("DP-1".into()),
    };
    let first = client
        .request(&ClientMessage::Observe {
            request_id: RequestId::new(2),
            request: ObserveRequest {
                source: source.clone(),
                continue_from: None,
                include_accessibility: false,
                accessibility_window: None,
                desktop: Some(DesktopSelector::Live {}),
            },
        })
        .await
        .unwrap();
    let ServerMessage::Observed {
        observation: first, ..
    } = first
    else {
        panic!("initial observation failed")
    };

    let continued = client
        .request(&ClientMessage::Observe {
            request_id: RequestId::new(3),
            request: ObserveRequest {
                source: source.clone(),
                continue_from: Some(first.id),
                include_accessibility: false,
                accessibility_window: None,
                desktop: Some(DesktopSelector::Live {}),
            },
        })
        .await
        .unwrap();
    let ServerMessage::Observed {
        observation: continued,
        ..
    } = continued
    else {
        panic!("continued observation failed")
    };

    assert_eq!(
        BASE64.decode(&first.image.data_base64).unwrap(),
        b"seeded-frame-a"
    );
    assert_eq!(
        BASE64.decode(&continued.image.data_base64).unwrap(),
        b"seeded-frame-b"
    );
    let continuity = continued.continuation.unwrap();
    assert_eq!(continuity.from, first.id);
    assert!(continuity.frame_changed);
    assert!(!continuity.geometry_changed);
    assert!(!continuity.focus_changed);

    let incompatible = client
        .request(&ClientMessage::Observe {
            request_id: RequestId::new(4),
            request: ObserveRequest {
                source: SourceSelector::Region {
                    output_id: OutputId("DP-1".into()),
                    region: LogicalRect {
                        origin: LogicalPoint { x: 0.0, y: 0.0 },
                        width: 100.0,
                        height: 100.0,
                    },
                },
                continue_from: Some(first.id),
                include_accessibility: false,
                accessibility_window: None,
                desktop: Some(DesktopSelector::Live {}),
            },
        })
        .await
        .unwrap();
    assert!(matches!(
        incompatible,
        ServerMessage::Error {
            error: ProtocolError {
                code: ErrorCode::InvalidRequest,
                ..
            },
            ..
        }
    ));

    drop(client);
    shutdown_tx.send(()).unwrap();
    task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn naming_a_window_to_read_without_asking_for_accessibility_is_an_invalid_request() {
    let path = test_socket();
    let service = ControllerService::bind_with_all_backends(
        &path,
        Duration::from_secs(30),
        Arc::new(FixedInspector),
        Arc::new(FixedCapturer),
        Arc::new(SuccessfulExecutor),
    )
    .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let mut client = ControllerClient::connect(&path, ClientId::new("named-window").unwrap())
        .await
        .unwrap();

    let response = client
        .request(&ClientMessage::Observe {
            request_id: RequestId::new(2),
            request: ObserveRequest {
                source: SourceSelector::Output {
                    output_id: OutputId("DP-1".into()),
                },
                continue_from: None,
                include_accessibility: false,
                accessibility_window: Some(WindowId("7".into())),
                desktop: Some(DesktopSelector::Live {}),
            },
        })
        .await
        .unwrap();

    let ServerMessage::Error { error, request_id } = response else {
        panic!("the named window was silently not read: {response:?}")
    };
    assert_eq!(request_id, Some(RequestId::new(2)));
    assert_eq!(error.code, ErrorCode::InvalidRequest, "{}", error.message);
    assert!(
        error.message.contains("include_accessibility"),
        "{}",
        error.message
    );

    drop(client);
    shutdown_tx.send(()).unwrap();
    task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn a_region_the_client_placed_outside_its_output_is_an_invalid_request() {
    let path = test_socket();
    let service = ControllerService::bind_with_all_backends(
        &path,
        Duration::from_secs(30),
        Arc::new(FixedInspector),
        Arc::new(FixedCapturer),
        Arc::new(SuccessfulExecutor),
    )
    .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let mut client = ControllerClient::connect(&path, ClientId::new("region-test").unwrap())
        .await
        .unwrap();

    // The output is 1920x1080 at the origin; the region hangs off its right edge.
    let response = client
        .request(&ClientMessage::Observe {
            request_id: RequestId::new(2),
            request: ObserveRequest {
                source: SourceSelector::Region {
                    output_id: OutputId("DP-1".into()),
                    region: LogicalRect {
                        origin: LogicalPoint {
                            x: 1900.0,
                            y: 100.0,
                        },
                        width: 100.0,
                        height: 100.0,
                    },
                },
                continue_from: None,
                include_accessibility: false,
                accessibility_window: None,
                desktop: Some(DesktopSelector::Live {}),
            },
        })
        .await
        .unwrap();

    let ServerMessage::Error { error, request_id } = response else {
        panic!("an out-of-output region was captured: {response:?}")
    };
    assert_eq!(request_id, Some(RequestId::new(2)));
    assert_eq!(error.code, ErrorCode::InvalidRequest, "{}", error.message);
    assert!(!error.retryable, "{}", error.message);
    assert!(
        error.message.contains("outside the selected output"),
        "{}",
        error.message
    );

    drop(client);
    shutdown_tx.send(()).unwrap();
    task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn tiled_window_limit_is_queryable_and_refused_before_screencopy() {
    let path = test_socket();
    let mut snapshot = FixedInspector.inspect(true).unwrap();
    snapshot.windows[0].logical_bounds = Some(LogicalRect {
        origin: LogicalPoint { x: 100.0, y: 100.0 },
        width: 800.0,
        height: 600.0,
    });
    snapshot.windows[0].is_floating = false;
    snapshot.windows[0].capture = waldo_protocol::WindowCaptureCapability {
        available: false,
        limitation: Some(
            "tiled-window capture is unavailable; observe the containing output instead".into(),
        ),
    };
    let calls = Arc::new(AtomicUsize::new(0));
    let service = ControllerService::bind_with_all_backends(
        &path,
        Duration::from_secs(30),
        Arc::new(MutableInspector {
            snapshot: Arc::new(Mutex::new(snapshot)),
        }),
        Arc::new(CountingCapturer {
            calls: Arc::clone(&calls),
        }),
        Arc::new(SuccessfulExecutor),
    )
    .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let mut client = ControllerClient::connect(&path, ClientId::new("tiled-capture-test").unwrap())
        .await
        .unwrap();

    let queried = client
        .request(&ClientMessage::Query {
            request_id: RequestId::new(2),
            request: QueryRequest {
                include_windows: true,
                desktop: Some(DesktopSelector::Live {}),
            },
        })
        .await
        .unwrap();
    let ServerMessage::Queried { result, .. } = queried else {
        panic!("window capability query failed")
    };
    assert!(!result.windows[0].capture.available);
    assert!(
        result.windows[0]
            .capture
            .limitation
            .as_deref()
            .is_some_and(|limitation| limitation.contains("tiled-window"))
    );

    let refused = client
        .request(&ClientMessage::Observe {
            request_id: RequestId::new(3),
            request: ObserveRequest {
                source: SourceSelector::Window {
                    window_id: WindowId("41".into()),
                },
                continue_from: None,
                include_accessibility: false,
                accessibility_window: None,
                desktop: Some(DesktopSelector::Live {}),
            },
        })
        .await
        .unwrap();
    assert!(matches!(
        refused,
        ServerMessage::Error {
            error: ProtocolError {
                code: ErrorCode::UnsupportedCapability,
                ..
            },
            ..
        }
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    drop(client);
    shutdown_tx.send(()).unwrap();
    task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn floating_window_reports_the_exact_output_crop_consumed_by_screencopy() {
    let path = test_socket();
    let mut snapshot = FixedInspector.inspect(true).unwrap();
    let bounds = LogicalRect {
        origin: LogicalPoint { x: 120.0, y: 80.0 },
        width: 800.0,
        height: 600.0,
    };
    snapshot.windows[0].logical_bounds = Some(bounds);
    snapshot.windows[0].is_floating = true;
    snapshot.windows[0].workspace_id = Some(waldo_protocol::WorkspaceId::new(1));
    snapshot.windows[0].capture = waldo_protocol::WindowCaptureCapability {
        available: true,
        limitation: Some("foreground output crop".into()),
    };
    snapshot.workspaces = vec![waldo_protocol::WorkspaceState {
        id: waldo_protocol::WorkspaceId::new(1),
        index: 1,
        name: None,
        output_id: Some(OutputId("DP-1".into())),
        active: true,
        focused: true,
    }];
    let regions = Arc::new(Mutex::new(Vec::new()));
    let service = ControllerService::bind_with_all_backends(
        &path,
        Duration::from_secs(30),
        Arc::new(MutableInspector {
            snapshot: Arc::new(Mutex::new(snapshot)),
        }),
        Arc::new(RegionRecordingCapturer {
            regions: Arc::clone(&regions),
        }),
        Arc::new(SuccessfulExecutor),
    )
    .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let mut client =
        ControllerClient::connect(&path, ClientId::new("floating-capture-test").unwrap())
            .await
            .unwrap();

    let observed = client
        .request(&ClientMessage::Observe {
            request_id: RequestId::new(2),
            request: ObserveRequest {
                source: SourceSelector::Window {
                    window_id: WindowId("41".into()),
                },
                continue_from: None,
                include_accessibility: false,
                accessibility_window: None,
                desktop: Some(DesktopSelector::Live {}),
            },
        })
        .await
        .unwrap();
    let ServerMessage::Observed { observation, .. } = observed else {
        panic!("floating-window observation failed")
    };
    assert_eq!(
        BASE64.decode(&observation.image.data_base64).unwrap(),
        b"floating-window-marker"
    );
    assert_eq!(
        observation.capture.route,
        waldo_protocol::CaptureRoute::VisibleWindowCrop
    );
    assert_eq!(observation.capture.output_local_bounds, Some(bounds));
    assert_eq!(observation.coordinates.logical_bounds, bounds);
    assert_eq!(
        observation.coordinates.source_pixels,
        waldo_protocol::PixelSize {
            width: 800,
            height: 600,
        }
    );
    assert_eq!(
        regions.lock().unwrap().as_slice(),
        &[
            RecordedRegion {
                output: "DP-1".into(),
                x: 120,
                y: 80,
                width: 800,
                height: 600,
            },
            RecordedRegion {
                output: "DP-1".into(),
                x: 120,
                y: 80,
                width: 800,
                height: 600,
            },
        ]
    );

    drop(client);
    shutdown_tx.send(()).unwrap();
    task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn topology_mutation_refreshes_query_observe_grounding_and_final_dispatch() {
    let path = test_socket();
    let snapshot = Arc::new(Mutex::new(FixedInspector.inspect(false).unwrap()));
    let inspector = MutableInspector {
        snapshot: Arc::clone(&snapshot),
    };
    let recorded_actions = Arc::new(Mutex::new(Vec::new()));
    let service = ControllerService::bind_with_all_backends(
        &path,
        Duration::from_secs(30),
        Arc::new(inspector),
        Arc::new(ContinuationCapturer {
            calls: AtomicUsize::new(0),
        }),
        Arc::new(RecordingPointerExecutor {
            actions: Arc::clone(&recorded_actions),
        }),
    )
    .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let mut client = ControllerClient::connect(&path, ClientId::new("topology-test").unwrap())
        .await
        .unwrap();

    let before = client
        .request(&ClientMessage::Observe {
            request_id: RequestId::new(2),
            request: ObserveRequest {
                source: SourceSelector::Output {
                    output_id: OutputId("DP-1".into()),
                },
                continue_from: None,
                include_accessibility: false,
                accessibility_window: None,
                desktop: Some(DesktopSelector::Live {}),
            },
        })
        .await
        .unwrap();
    let ServerMessage::Observed {
        observation: before,
        ..
    } = before
    else {
        panic!("initial topology observation failed")
    };

    {
        let mut topology = snapshot.lock().unwrap();
        topology.outputs[0].id = OutputId("DP-2".into());
        topology.outputs[0].name = "DP-2".into();
        topology.outputs[0].logical_bounds.origin.x = 1920.0;
    }

    let queried = client
        .request(&ClientMessage::Query {
            request_id: RequestId::new(3),
            request: QueryRequest {
                include_windows: false,
                desktop: Some(DesktopSelector::Live {}),
            },
        })
        .await
        .unwrap();
    let ServerMessage::Queried { result, .. } = queried else {
        panic!("topology query failed")
    };
    assert_eq!(result.outputs[0].id, OutputId("DP-2".into()));

    let stale = client
        .request(&ClientMessage::Act {
            request_id: RequestId::new(4),
            request: waldo_protocol::ActRequest {
                observation_id: before.id,
                actions: vec![Action::PointerMoveAbsolute {
                    position: LogicalPoint { x: 100.0, y: 100.0 },
                }],
                verification: Vec::new(),
            },
        })
        .await
        .unwrap();
    assert!(matches!(
        stale,
        ServerMessage::Error {
            error: ProtocolError {
                code: ErrorCode::TargetLost,
                ..
            },
            ..
        }
    ));
    assert!(recorded_actions.lock().unwrap().is_empty());

    let refreshed = client
        .request(&ClientMessage::Observe {
            request_id: RequestId::new(5),
            request: ObserveRequest {
                source: SourceSelector::Output {
                    output_id: OutputId("DP-2".into()),
                },
                continue_from: None,
                include_accessibility: false,
                accessibility_window: None,
                desktop: Some(DesktopSelector::Live {}),
            },
        })
        .await
        .unwrap();
    let ServerMessage::Observed {
        observation: refreshed,
        ..
    } = refreshed
    else {
        panic!("refreshed topology observation failed")
    };
    let target = LogicalPoint {
        x: 2220.0,
        y: 300.0,
    };
    let acted = client
        .request(&ClientMessage::Act {
            request_id: RequestId::new(6),
            request: waldo_protocol::ActRequest {
                observation_id: refreshed.id,
                actions: vec![Action::PointerMoveAbsolute { position: target }],
                verification: Vec::new(),
            },
        })
        .await
        .unwrap();
    assert!(matches!(acted, ServerMessage::Acted { .. }));
    assert_eq!(
        recorded_actions.lock().unwrap().as_slice(),
        &[Action::PointerMoveAbsolute { position: target }]
    );

    drop(client);
    shutdown_tx.send(()).unwrap();
    task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn cross_output_drag_refusal_reaches_no_input_consumer_and_leaves_no_lease() {
    let path = test_socket();
    let mut topology = FixedInspector.inspect(false).unwrap();
    let mut second = topology.outputs[0].clone();
    second.id = OutputId("DP-2".into());
    second.name = "DP-2".into();
    second.logical_bounds.origin.x = 1920.0;
    topology.outputs.push(second);
    let inspector = MutableInspector {
        snapshot: Arc::new(Mutex::new(topology)),
    };
    let recorded_actions = Arc::new(Mutex::new(Vec::new()));
    let service = ControllerService::bind_with_all_backends(
        &path,
        Duration::from_secs(30),
        Arc::new(inspector),
        Arc::new(FixedCapturer),
        Arc::new(RecordingPointerExecutor {
            actions: Arc::clone(&recorded_actions),
        }),
    )
    .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let mut client = ControllerClient::connect(&path, ClientId::new("cross-output-test").unwrap())
        .await
        .unwrap();
    let observed = client
        .request(&ClientMessage::Observe {
            request_id: RequestId::new(2),
            request: ObserveRequest {
                source: SourceSelector::Output {
                    output_id: OutputId("DP-1".into()),
                },
                continue_from: None,
                include_accessibility: false,
                accessibility_window: None,
                desktop: Some(DesktopSelector::Live {}),
            },
        })
        .await
        .unwrap();
    let ServerMessage::Observed { observation, .. } = observed else {
        panic!("cross-output test observation failed")
    };
    let refused = client
        .request(&ClientMessage::Act {
            request_id: RequestId::new(3),
            request: waldo_protocol::ActRequest {
                observation_id: observation.id,
                actions: vec![Action::PointerDrag {
                    from: LogicalPoint {
                        x: 1800.0,
                        y: 500.0,
                    },
                    to: LogicalPoint {
                        x: 2100.0,
                        y: 500.0,
                    },
                    button: waldo_protocol::PointerButton::Primary,
                    duration_ms: 250,
                }],
                verification: Vec::new(),
            },
        })
        .await
        .unwrap();
    let ServerMessage::Error { error, .. } = refused else {
        panic!("cross-output drag was not refused")
    };
    assert_eq!(error.code, ErrorCode::UnsupportedCapability);
    assert!(
        error
            .message
            .contains("before pointer movement or button press")
    );
    assert!(recorded_actions.lock().unwrap().is_empty());

    let queried = client
        .request(&ClientMessage::Query {
            request_id: RequestId::new(4),
            request: QueryRequest {
                include_windows: false,
                desktop: Some(DesktopSelector::Live {}),
            },
        })
        .await
        .unwrap();
    let ServerMessage::Queried { result, .. } = queried else {
        panic!("post-refusal query failed")
    };
    assert_eq!(result.driving_session, None);
    assert_eq!(result.driving_connection, None);

    drop(client);
    shutdown_tx.send(()).unwrap();
    task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn actions_against_unknown_observations_fail_stale() {
    let path = test_socket();
    let service = bind_test_service(&path);
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let mut client = ControllerClient::connect(&path, ClientId::new("test-cli").unwrap())
        .await
        .unwrap();

    let response = client
        .request(&ClientMessage::Act {
            request_id: RequestId::new(2),
            request: waldo_protocol::ActRequest {
                observation_id: waldo_protocol::ObservationId::new(1),
                actions: Vec::new(),
                verification: Vec::new(),
            },
        })
        .await
        .unwrap();

    assert!(matches!(
        response,
        ServerMessage::Error {
            error: waldo_protocol::ProtocolError {
                code: ErrorCode::StaleObservation,
                ..
            },
            ..
        }
    ));
    let response = client
        .request(&ClientMessage::Query {
            request_id: RequestId::new(3),
            request: QueryRequest {
                include_windows: false,
                desktop: Some(DesktopSelector::Live {}),
            },
        })
        .await
        .unwrap();
    let ServerMessage::Queried { result, .. } = response else {
        panic!("controller did not return lease state")
    };
    assert_eq!(result.driving_session, None);
    drop(client);
    shutdown_tx.send(()).unwrap();
    task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn pipelined_act_then_stop_never_executes_after_stop_completion() {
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
    let task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let mut stream = tokio::net::UnixStream::connect(&path).await.unwrap();
    write_message(
        &mut stream,
        &ClientMessage::Hello {
            request_id: RequestId::new(1),
            schema_major: SCHEMA_MAJOR_VERSION,
            client_id: ClientId::new("cancellation-test").unwrap(),
        },
    )
    .await
    .unwrap();
    let _: ServerMessage = read_message(&mut stream).await.unwrap();
    write_message(
        &mut stream,
        &ClientMessage::Observe {
            request_id: RequestId::new(2),
            request: ObserveRequest {
                source: SourceSelector::Output {
                    output_id: OutputId("DP-1".into()),
                },
                continue_from: None,
                include_accessibility: false,
                accessibility_window: None,
                desktop: Some(DesktopSelector::Live {}),
            },
        },
    )
    .await
    .unwrap();
    let observed: ServerMessage = read_message(&mut stream).await.unwrap();
    let ServerMessage::Observed { observation, .. } = observed else {
        panic!("test observation failed")
    };
    write_message(
        &mut stream,
        &ClientMessage::Act {
            request_id: RequestId::new(3),
            request: waldo_protocol::ActRequest {
                observation_id: observation.id,
                actions: vec![Action::KeyChord {
                    keys: vec!["Return".into()],
                }],
                verification: Vec::new(),
            },
        },
    )
    .await
    .unwrap();
    write_message(
        &mut stream,
        &ClientMessage::Stop {
            request_id: RequestId::new(4),
            request: StopRequest::default(),
        },
    )
    .await
    .unwrap();
    let first: ServerMessage = read_message(&mut stream).await.unwrap();
    let second: ServerMessage = read_message(&mut stream).await.unwrap();
    let responses = [first, second];
    assert!(
        responses
            .iter()
            .any(|response| matches!(response, ServerMessage::Stopped { .. }))
    );
    let acted = responses
        .into_iter()
        .find_map(|response| match response {
            ServerMessage::Acted { result, .. } => Some(result),
            _ => None,
        })
        .expect("Act must return its cancellation receipts");
    assert_eq!(acted.stop_reason, StopReason::Cancelled);
    assert_eq!(acted.application_outcome, ApplicationOutcome::Inconclusive);
    assert!(acted.observation.is_none());
    assert_eq!(acted.completion_evidence.frames_compared, Some(0));
    assert!(!acted.completion_evidence.settle_deadline_reached);
    // The keyboard action is routed to the blocking desktop executor. Stop may
    // cancel the batch before or after its dispatch began; either way nothing
    // may still be executing once Stop has answered.
    let backend_started = started_rx.try_recv().is_ok();
    assert!(!backend_started || finished.load(Ordering::Acquire));

    drop(stream);
    shutdown_tx.send(()).unwrap();
    task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn a_stop_withdraws_the_acts_queued_behind_the_running_one() {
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
    let task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let mut stream = tokio::net::UnixStream::connect(&path).await.unwrap();
    write_message(
        &mut stream,
        &ClientMessage::Hello {
            request_id: RequestId::new(1),
            schema_major: SCHEMA_MAJOR_VERSION,
            client_id: ClientId::new("queued-act-test").unwrap(),
        },
    )
    .await
    .unwrap();
    let _: ServerMessage = read_message(&mut stream).await.unwrap();
    write_message(
        &mut stream,
        &ClientMessage::Observe {
            request_id: RequestId::new(2),
            request: ObserveRequest {
                source: SourceSelector::Output {
                    output_id: OutputId("DP-1".into()),
                },
                continue_from: None,
                include_accessibility: false,
                accessibility_window: None,
                desktop: Some(DesktopSelector::Live {}),
            },
        },
    )
    .await
    .unwrap();
    let ServerMessage::Observed { observation, .. } = read_message(&mut stream).await.unwrap()
    else {
        panic!("test observation failed")
    };
    let act = |id| ClientMessage::Act {
        request_id: RequestId::new(id),
        request: waldo_protocol::ActRequest {
            observation_id: observation.id,
            actions: vec![Action::KeyChord {
                keys: vec!["Return".into()],
            }],
            verification: Vec::new(),
        },
    };
    write_message(&mut stream, &act(3)).await.unwrap();
    let started_rx = tokio::task::spawn_blocking(move || {
        started_rx.recv_timeout(Duration::from_secs(30)).unwrap();
        started_rx
    })
    .await
    .unwrap();
    // Read in order, so both later Acts are queued when the Stop arrives.
    write_message(&mut stream, &act(4)).await.unwrap();
    write_message(&mut stream, &act(5)).await.unwrap();
    write_message(
        &mut stream,
        &ClientMessage::Stop {
            request_id: RequestId::new(6),
            request: StopRequest::default(),
        },
    )
    .await
    .unwrap();

    let mut withdrawn = Vec::new();
    loop {
        let response: ServerMessage =
            tokio::time::timeout(Duration::from_secs(30), read_message(&mut stream))
                .await
                .expect("the controller answered every request")
                .unwrap();
        match response {
            ServerMessage::Error {
                request_id: Some(request_id),
                error,
            } => {
                assert_eq!(error.code, ErrorCode::Cancelled, "{error:?}");
                assert!(!error.retryable, "{error:?}");
                withdrawn.push(request_id.get());
            }
            ServerMessage::Acted { request_id, .. } => assert_eq!(request_id.get(), 3),
            ServerMessage::Stopped { .. } => break,
            other => panic!("unexpected response {other:?}"),
        }
    }
    assert_eq!(
        withdrawn,
        [4, 5],
        "each queued Act is answered before the Stop"
    );
    assert!(finished.load(Ordering::Acquire));
    let started_again =
        tokio::task::spawn_blocking(move || started_rx.recv_timeout(Duration::from_millis(300)))
            .await
            .unwrap();
    assert!(
        started_again.is_err(),
        "an Act queued before the Stop ran after it"
    );

    drop(stream);
    shutdown_tx.send(()).unwrap();
    task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn a_request_split_across_batch_completion_is_read_whole() {
    let path = test_socket();
    let (started_tx, started_rx) = mpsc::channel();
    let (proceed_tx, proceed_rx) = mpsc::channel();
    let service = ControllerService::bind_with_all_backends(
        &path,
        Duration::from_secs(30),
        Arc::new(FixedInspector),
        Arc::new(FixedCapturer),
        Arc::new(GatedExecutor {
            started: started_tx,
            proceed: Mutex::new(proceed_rx),
        }),
    )
    .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let mut stream = connect_and_start_blocking_act(&path, "split-frame-test").await;
    tokio::task::spawn_blocking(move || started_rx.recv_timeout(Duration::from_secs(30)))
        .await
        .unwrap()
        .unwrap();

    let payload = serde_json::to_vec(&ClientMessage::Query {
        request_id: RequestId::new(4),
        request: QueryRequest {
            include_windows: false,
            desktop: Some(DesktopSelector::Live {}),
        },
    })
    .unwrap();
    let (head, tail) = payload.split_at(payload.len() / 2);
    stream.write_u32(payload.len() as u32).await.unwrap();
    stream.write_all(head).await.unwrap();
    stream.flush().await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;

    proceed_tx.send(()).unwrap();
    let acted: ServerMessage =
        tokio::time::timeout(Duration::from_secs(30), read_message(&mut stream))
            .await
            .expect("the batch must complete")
            .unwrap();
    assert!(
        matches!(acted, ServerMessage::Acted { .. }),
        "unexpected response: {acted:?}"
    );

    stream.write_all(tail).await.unwrap();
    stream.flush().await.unwrap();
    let queried: ServerMessage =
        tokio::time::timeout(Duration::from_secs(30), read_message(&mut stream))
            .await
            .expect("the split request must be answered")
            .unwrap();
    assert!(
        matches!(
            queried,
            ServerMessage::Queried { request_id, .. } if request_id == RequestId::new(4)
        ),
        "unexpected response: {queried:?}"
    );

    drop(stream);
    shutdown_tx.send(()).unwrap();
    task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn stop_response_waits_for_an_active_executor_to_quiesce() {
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
    let task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let mut stream = connect_and_start_blocking_act(&path, "stop-quiescence-test").await;
    tokio::task::spawn_blocking(move || started_rx.recv_timeout(Duration::from_secs(30)))
        .await
        .unwrap()
        .unwrap();

    write_message(
        &mut stream,
        &ClientMessage::Stop {
            request_id: RequestId::new(4),
            request: StopRequest::default(),
        },
    )
    .await
    .unwrap();
    let first: ServerMessage = read_message(&mut stream).await.unwrap();
    let second: ServerMessage = read_message(&mut stream).await.unwrap();
    assert!(
        [first, second]
            .iter()
            .any(|response| matches!(response, ServerMessage::Stopped { .. }))
    );
    assert!(finished.load(Ordering::Acquire));

    drop(stream);
    shutdown_tx.send(()).unwrap();
    task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

struct CaptureStopProbe {
    token: Mutex<Option<ExecutionToken>>,
    capture_started: Mutex<Option<oneshot::Sender<ExecutionToken>>>,
    resume_capture: Mutex<mpsc::Receiver<()>>,
    cleanup_started: Mutex<Option<oneshot::Sender<()>>>,
    resume_cleanup: Mutex<mpsc::Receiver<()>>,
    captures: AtomicUsize,
    blocked_capture: usize,
    /// Whether the blocked capture was asked for without the pointer.
    blocked_cursor_free: AtomicBool,
    capture_returning: AtomicBool,
    fail_capture: bool,
}

impl ActionExecutor for CaptureStopProbe {
    fn execute(
        &self,
        action: &Action,
        cancellation: &ExecutionToken,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        *self.token.lock().unwrap() = Some(cancellation.clone());
        SuccessfulExecutor.execute(action, cancellation)
    }

    fn release_all(&self) -> Option<String> {
        assert!(self.capture_returning.load(Ordering::SeqCst));
        assert_eq!(
            self.captures.load(Ordering::SeqCst),
            self.blocked_capture + 1
        );
        self.cleanup_started
            .lock()
            .unwrap()
            .take()
            .unwrap()
            .send(())
            .unwrap();
        self.resume_cleanup
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(30))
            .unwrap();
        None
    }
}

impl CaptureStopProbe {
    fn capture(&self, output_name: &str, cursor_free: bool) -> Result<Capture, CaptureError> {
        let mut capture = FixedCapturer.capture_output(output_name)?;
        if self.captures.fetch_add(1, Ordering::SeqCst) == self.blocked_capture {
            self.blocked_cursor_free
                .store(cursor_free, Ordering::SeqCst);
            let token = self.token.lock().unwrap().take().unwrap();
            self.capture_started
                .lock()
                .unwrap()
                .take()
                .unwrap()
                .send(token)
                .unwrap();
            self.resume_capture
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(30))
                .unwrap();
            self.capture_returning.store(true, Ordering::SeqCst);
            if self.fail_capture {
                return Err(CaptureError::CompositorFailed);
            }
            // A frame_changed wait would succeed if it used these pixels.
            capture.png = b"application-changed".to_vec();
        }
        Ok(capture)
    }
}

impl ScreenCapturer for CaptureStopProbe {
    fn available(&self) -> bool {
        true
    }

    fn capture_output(&self, output_name: &str) -> Result<Capture, CaptureError> {
        self.capture(output_name, false)
    }

    fn capture_application_output(&self, output_name: &str) -> Result<Capture, CaptureError> {
        self.capture(output_name, true)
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

enum StopDuringCapture {
    Sampling { fail: bool },
    FrameWait,
    CaptureAction { fail: bool },
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_during_sampling_waits_for_the_in_flight_capture_then_releases_input() {
    let result = stop_during_capture(StopDuringCapture::Sampling { fail: false }).await;
    assert!(result.completion_error.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_during_sampling_preserves_an_in_flight_backend_failure() {
    let result = stop_during_capture(StopDuringCapture::Sampling { fail: true }).await;
    assert_eq!(
        result.completion_error.unwrap().code,
        ErrorCode::BackendFailure
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_during_frame_changed_wait_discards_the_in_flight_frame() {
    let result = stop_during_capture(StopDuringCapture::FrameWait).await;
    assert_interrupted_capture_action(result, ErrorCode::Cancelled);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_during_capture_action_discards_the_in_flight_frame() {
    let result = stop_during_capture(StopDuringCapture::CaptureAction { fail: false }).await;
    assert_interrupted_capture_action(result, ErrorCode::Cancelled);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_during_capture_action_preserves_a_cursor_free_read_failure() {
    let result = stop_during_capture(StopDuringCapture::CaptureAction { fail: true }).await;
    assert_interrupted_capture_action(result, ErrorCode::BackendFailure);
}

fn assert_interrupted_capture_action(result: ActResult, error: ErrorCode) {
    assert_eq!(result.receipts[0].status, ReceiptStatus::Executed);
    assert_eq!(result.first_not_executed, Some(1));
    let receipt = &result.receipts[1];
    assert_eq!(receipt.status, ReceiptStatus::Failed);
    assert_eq!(receipt.error.as_ref().unwrap().code, error);
    assert_eq!(receipt.predicate_result, None);
    assert!(result.observation.is_none());
}

async fn stop_during_capture(during: StopDuringCapture) -> ActResult {
    let path = test_socket();
    let (started_tx, started_rx) = oneshot::channel();
    let (resume_tx, resume_rx) = mpsc::channel();
    let (cleanup_tx, cleanup_rx) = oneshot::channel();
    let (resume_cleanup_tx, resume_cleanup_rx) = mpsc::channel();
    let sampling = matches!(during, StopDuringCapture::Sampling { .. });
    let probe = Arc::new(CaptureStopProbe {
        token: Mutex::new(None),
        capture_started: Mutex::new(Some(started_tx)),
        resume_capture: Mutex::new(resume_rx),
        cleanup_started: Mutex::new(Some(cleanup_tx)),
        resume_cleanup: Mutex::new(resume_cleanup_rx),
        captures: AtomicUsize::new(0),
        // Observe takes two reads. Block the first read of the second
        // post-action sample, or the last read of the controller-owned action.
        blocked_capture: if sampling { 4 } else { 3 },
        blocked_cursor_free: AtomicBool::new(false),
        capture_returning: AtomicBool::new(false),
        fail_capture: matches!(
            during,
            StopDuringCapture::Sampling { fail: true }
                | StopDuringCapture::CaptureAction { fail: true }
        ),
    });
    let service = ControllerService::bind_with_all_backends(
        &path,
        Duration::from_secs(30),
        Arc::new(FixedInspector),
        probe.clone(),
        probe.clone(),
    )
    .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let stream = start_act(&path, "stop-capture-test", |observation_id| {
        let mut actions = vec![Action::KeyChord {
            keys: vec!["Return".into()],
        }];
        actions.extend(match during {
            StopDuringCapture::Sampling { .. } => None,
            StopDuringCapture::FrameWait => Some(Action::Wait {
                predicate: Predicate::FrameChanged {
                    from: observation_id,
                },
                timeout_ms: 0,
            }),
            StopDuringCapture::CaptureAction { .. } => Some(Action::Capture {
                source: SourceSelector::Output {
                    output_id: OutputId("DP-1".into()),
                },
            }),
        });
        actions
    })
    .await;
    let cancellation = tokio::time::timeout(Duration::from_secs(30), started_rx)
        .await
        .expect("Act must reach the blocked capture")
        .unwrap();
    assert_eq!(
        probe.blocked_cursor_free.load(Ordering::SeqCst),
        !sampling,
        "a frame's first read has the pointer in it, and its second has not"
    );

    let (mut reader, mut writer) = stream.into_split();
    let (responses_tx, mut responses) = async_mpsc::channel(2);
    let reader_task = tokio::spawn(async move {
        for _ in 0..2 {
            let response = read_message::<_, ServerMessage>(&mut reader).await.unwrap();
            responses_tx.send(response).await.unwrap();
        }
    });
    write_message(
        &mut writer,
        &ClientMessage::Stop {
            request_id: RequestId::new(4),
            request: StopRequest::default(),
        },
    )
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while !cancellation.is_cancelled() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("Stop must cancel Act while its capture is blocked");
    assert!(
        tokio::time::timeout(Duration::from_millis(50), responses.recv())
            .await
            .is_err(),
        "a reply arrived before the capture could return"
    );
    resume_tx.send(()).unwrap();

    tokio::time::timeout(Duration::from_secs(30), cleanup_rx)
        .await
        .expect("Stop must start cleanup after the capture returns")
        .unwrap();
    let mut acted = None;
    let before_cleanup = tokio::time::timeout(Duration::from_millis(50), async {
        loop {
            match responses.recv().await.expect("response reader closed") {
                ServerMessage::Acted { result, .. } if acted.is_none() => acted = Some(result),
                other => return other,
            }
        }
    })
    .await;
    assert!(
        before_cleanup.is_err(),
        "reply before cleanup finished: {before_cleanup:?}"
    );
    resume_cleanup_tx.send(()).unwrap();

    let mut stopped = false;
    for _ in 0..(if acted.is_some() { 1 } else { 2 }) {
        let response = tokio::time::timeout(Duration::from_secs(30), responses.recv())
            .await
            .expect("Stop and Act must answer")
            .unwrap();
        match response {
            ServerMessage::Stopped { result, .. } => {
                assert_eq!(result.released_sessions.len(), 1);
                stopped = true;
            }
            ServerMessage::Acted { result, .. } => acted = Some(result),
            other => panic!("unexpected response: {other:?}"),
        }
    }
    let result = acted.expect("Act must return the receipts it collected");
    assert!(stopped);
    assert_eq!(result.stop_reason, StopReason::Cancelled);
    assert_eq!(result.application_outcome, ApplicationOutcome::Inconclusive);
    assert_eq!(
        result.completion_evidence.frames_compared,
        Some(u32::from(sampling))
    );
    assert!(!result.completion_evidence.settle_deadline_reached);
    assert_eq!(result.observation.is_some(), sampling);

    reader_task.await.unwrap();
    drop(writer);
    shutdown_tx.send(()).unwrap();
    task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(path.parent().unwrap());
    result
}

#[tokio::test]
async fn handover_response_waits_for_the_old_executor_to_quiesce() {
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
    let task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let target = ControllerClient::connect(&path, ClientId::new("handover-target").unwrap())
        .await
        .unwrap();
    let mut owner = connect_and_start_blocking_act(&path, "handover-owner").await;
    tokio::task::spawn_blocking(move || started_rx.recv_timeout(Duration::from_secs(30)))
        .await
        .unwrap()
        .unwrap();

    write_message(
        &mut owner,
        &ClientMessage::Handover {
            request_id: RequestId::new(4),
            request: HandoverRequest {
                target: target.connection_id(),
                desktop: None,
            },
        },
    )
    .await
    .unwrap();
    let first: ServerMessage = read_message(&mut owner).await.unwrap();
    let second: ServerMessage = read_message(&mut owner).await.unwrap();
    let handed_over = [first, second]
        .into_iter()
        .find_map(|response| match response {
            ServerMessage::HandedOver { result, .. } => Some(result),
            _ => None,
        })
        .expect("Handover must return after the cancelled Act");
    assert!(finished.load(Ordering::Acquire));
    assert_eq!(handed_over.owner, target.connection_id());

    drop(owner);
    drop(target);
    shutdown_tx.send(()).unwrap();
    task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn service_shutdown_waits_for_blocking_executor_quiescence() {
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
    let task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let stream = connect_and_start_blocking_act(&path, "shutdown-test").await;
    tokio::task::spawn_blocking(move || started_rx.recv_timeout(Duration::from_secs(30)))
        .await
        .unwrap()
        .unwrap();

    shutdown_tx.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(30), task)
        .await
        .expect("service shutdown did not quiesce its executor")
        .unwrap()
        .unwrap();
    assert!(finished.load(Ordering::Acquire));

    drop(stream);
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn service_shutdown_does_not_wait_for_an_idle_pre_handshake_peer() {
    let path = test_socket();
    let service = bind_test_service(&path);
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let stream = tokio::net::UnixStream::connect(&path).await.unwrap();

    shutdown_tx.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(30), task)
        .await
        .expect("pre-handshake peer prevented service shutdown")
        .unwrap()
        .unwrap();

    drop(stream);
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn service_shutdown_abandons_blocked_query_and_act_replies() {
    struct LargePostActionCapture(AtomicUsize);

    impl ScreenCapturer for LargePostActionCapture {
        fn available(&self) -> bool {
            true
        }

        fn capture_output(&self, output: &str) -> Result<Capture, CaptureError> {
            let mut capture = FixedCapturer.capture_output(output)?;
            // The initial Observe must fit before the client sends Act.
            if self.0.fetch_add(1, Ordering::Relaxed) >= 2 {
                capture.png = vec![0; 2 * 1024 * 1024];
            }
            Ok(capture)
        }

        fn capture_region(
            &self,
            output: &str,
            _x: i32,
            _y: i32,
            _width: i32,
            _height: i32,
        ) -> Result<Capture, CaptureError> {
            self.capture_output(output)
        }
    }

    let path = test_socket();
    let mut snapshot = FixedInspector.inspect(true).unwrap();
    snapshot.windows[0].title = Some("w".repeat(2 * 1024 * 1024));
    let service = ControllerService::bind_with_all_backends(
        &path,
        Duration::from_secs(30),
        Arc::new(MutableInspector {
            snapshot: Arc::new(Mutex::new(snapshot)),
        }),
        Arc::new(LargePostActionCapture(AtomicUsize::new(0))),
        Arc::new(SuccessfulExecutor),
    )
    .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));

    let mut act_peer = start_act(&path, "act-non-reader", |_| Vec::new()).await;
    let mut query_peer = tokio::net::UnixStream::connect(&path).await.unwrap();
    write_message(
        &mut query_peer,
        &ClientMessage::Hello {
            request_id: RequestId::new(1),
            schema_major: SCHEMA_MAJOR_VERSION,
            client_id: ClientId::new("query-non-reader").unwrap(),
        },
    )
    .await
    .unwrap();
    let connected: ServerMessage = read_message(&mut query_peer).await.unwrap();
    assert!(matches!(connected, ServerMessage::Connected { .. }));
    write_message(
        &mut query_peer,
        &ClientMessage::Query {
            request_id: RequestId::new(2),
            request: QueryRequest {
                include_windows: true,
                desktop: Some(DesktopSelector::Live {}),
            },
        },
    )
    .await
    .unwrap();

    // A frame header shows the server has started the reply. Leave the
    // payload in the socket so the server cannot finish the write.
    let mut replies = Vec::new();
    for (name, peer) in [("Query", &mut query_peer), ("Act", &mut act_peer)] {
        let payload_len = tokio::time::timeout(Duration::from_secs(30), peer.read_u32())
            .await
            .unwrap_or_else(|_| panic!("{name} reply never started"))
            .unwrap() as usize;
        assert!(payload_len >= 2 * 1024 * 1024, "{name} reply was too small");
        replies.push((name, peer, payload_len));
    }

    shutdown_tx.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(30), task)
        .await
        .expect("a blocked reply prevented service shutdown")
        .unwrap()
        .unwrap();

    for (name, peer, payload_len) in replies {
        let mut received = Vec::new();
        peer.read_to_end(&mut received).await.unwrap();
        assert!(
            !received.is_empty() && received.len() < payload_len,
            "{name} reply was not interrupted: {} of {payload_len} bytes",
            received.len(),
        );
    }
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn abnormal_client_disconnect_waits_for_executor_quiescence() {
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
    let task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let mut stream = connect_and_start_blocking_act(&path, "disconnect-test").await;
    tokio::task::spawn_blocking(move || started_rx.recv_timeout(Duration::from_secs(30)))
        .await
        .unwrap()
        .unwrap();

    stream.write_u32(u32::MAX).await.unwrap();
    drop(stream);
    tokio::time::timeout(Duration::from_secs(30), async {
        while !finished.load(Ordering::Acquire) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("disconnect did not quiesce its executor");

    shutdown_tx.send(()).unwrap();
    task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn wait_and_capture_actions_return_predicate_and_selected_frame_evidence() {
    let result = wait_and_capture_batch(false, Vec::new()).await;

    assert_eq!(result.stop_reason, StopReason::Completed);
    assert_eq!(result.application_outcome, ApplicationOutcome::Inconclusive);
    // The output and its crop have different pixels. That difference
    // supplies no evidence of change in the returned region.
    assert_eq!(
        result.completion_evidence.frame_state,
        ApplicationFrameState::Unchanged
    );
    assert!(result.completion_evidence.settle_deadline_reached);
    assert_eq!(result.receipts[1].route, Some(ActionRoute::ControllerWait));
    assert_eq!(result.receipts[1].predicate_result, Some(true));
    assert_eq!(result.receipts[2].route, Some(ActionRoute::Screencopy));
    assert_eq!(result.receipts[2].predicate_result, None);
}

#[tokio::test]
async fn a_new_source_whose_first_sample_outlasts_a_second_is_still_compared() {
    let result = wait_and_capture_batch(
        true,
        vec![Predicate::FocusedWindow {
            window_id: WindowId("41".into()),
        }],
    )
    .await;

    assert_eq!(result.stop_reason, StopReason::Completed);
    assert_eq!(result.verification, vec![true]);
    // The window stays open until a frame after the baseline has been
    // compared, and that frame held still.
    assert!(result.completion_evidence.frames_compared >= Some(1));
    assert_eq!(
        result.completion_evidence.frame_state,
        ApplicationFrameState::Unchanged
    );
    assert!(result.completion_evidence.settle_deadline_reached);
    assert_eq!(result.application_outcome, ApplicationOutcome::Completed);
}

/// One frame of a script: the frame without the pointer, and the frame
/// delivered with it.
struct ScriptedFrame {
    application: Vec<u8>,
    delivered: Vec<u8>,
}

/// Answers each frame from a script, taking `capture` to capture each pair,
/// and repeats the script's last frame once it has run out.
struct ScriptedFrameCapturer {
    frames: Vec<ScriptedFrame>,
    capture: Duration,
    taken: AtomicUsize,
}

impl ScriptedFrameCapturer {
    /// Frames whose bytes are no image, the same with the pointer and
    /// without it.
    fn placeholders(frames: &[&[u8]], capture: Duration) -> Self {
        Self::new(
            frames
                .iter()
                .map(|frame| ScriptedFrame {
                    application: frame.to_vec(),
                    delivered: frame.to_vec(),
                })
                .collect(),
            capture,
        )
    }

    /// Frames of `images`, captured every 30 milliseconds, each delivered
    /// with a pointer drawn on it in a new place, so that a comparison of the
    /// delivered frames sees a change wider than a caret at every one.
    fn images(images: Vec<image::RgbaImage>) -> Self {
        Self::new(
            images
                .into_iter()
                .enumerate()
                .map(|(index, image)| {
                    let mut delivered = image.clone();
                    let left = (index as u32 * 7) % (delivered.width() - 12);
                    for x in left..left + 12 {
                        for y in 0..delivered.height().min(16) {
                            delivered.put_pixel(x, y, image::Rgba([0, 0, 0, 255]));
                        }
                    }
                    ScriptedFrame {
                        application: png(&image),
                        delivered: png(&delivered),
                    }
                })
                .collect(),
            Duration::from_millis(30),
        )
    }

    fn new(frames: Vec<ScriptedFrame>, capture: Duration) -> Self {
        Self {
            frames,
            capture,
            taken: AtomicUsize::new(0),
        }
    }

    fn frame(&self, index: usize, bytes: impl Fn(&ScriptedFrame) -> &Vec<u8>) -> Capture {
        Capture {
            png: bytes(&self.frames[index.min(self.frames.len() - 1)]).clone(),
            width: 1920,
            height: 1080,
            captured_at_unix_ms: index as u64,
        }
    }
}

impl ScreenCapturer for ScriptedFrameCapturer {
    fn available(&self) -> bool {
        true
    }

    fn capture_output(&self, _output_name: &str) -> Result<Capture, CaptureError> {
        std::thread::sleep(self.capture);
        Ok(self.frame(self.taken.load(Ordering::SeqCst), |frame| &frame.delivered))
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

    fn capture_application_output(&self, _output_name: &str) -> Result<Capture, CaptureError> {
        Ok(
            self.frame(self.taken.fetch_add(1, Ordering::SeqCst), |frame| {
                &frame.application
            }),
        )
    }
}

/// The test output, at `scale` physical pixels to the logical pixel.
struct ScaledInspector(f64);

impl SessionInspector for ScaledInspector {
    fn inspect(&self, include_windows: bool) -> Result<NiriSnapshot, waldo_niri::InspectionError> {
        let mut snapshot = FixedInspector.inspect(include_windows)?;
        snapshot.outputs[0].scale = self.0;
        Ok(snapshot)
    }
}

/// Observes the output, the script's first frame, on an output at `scale`,
/// then acts on it, and returns the result. `actions` and `verification`
/// are given the observation acted on.
async fn act_on_scripted_frames_with(
    capturer: ScriptedFrameCapturer,
    scale: f64,
    actions: impl FnOnce(waldo_protocol::ObservationId) -> Vec<Action>,
    verification: impl FnOnce(waldo_protocol::ObservationId) -> Vec<Predicate>,
) -> ActResult {
    let path = test_socket();
    let service = ControllerService::bind_with_all_backends(
        &path,
        Duration::from_secs(30),
        Arc::new(ScaledInspector(scale)),
        Arc::new(capturer),
        Arc::new(SuccessfulExecutor),
    )
    .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let mut stream = start_act_verified(&path, "scripted-frames-test", actions, verification).await;
    let acted: ServerMessage = read_message(&mut stream).await.unwrap();
    let ServerMessage::Acted { result, .. } = acted else {
        panic!("Act did not return a result: {acted:?}")
    };

    drop(stream);
    shutdown_tx.send(()).unwrap();
    task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(path.parent().unwrap());
    result
}

fn key_a(_: waldo_protocol::ObservationId) -> Vec<Action> {
    vec![Action::KeyChord {
        keys: vec!["a".into()],
    }]
}

fn frame_changed(from: waldo_protocol::ObservationId) -> Vec<Predicate> {
    vec![Predicate::FrameChanged { from }]
}

/// Acts with a key on the script's first frame, at a scale of 1, verifying
/// nothing.
async fn act_on_scripted_frames(capturer: ScriptedFrameCapturer) -> ActResult {
    act_on_scripted_frames_with(capturer, 1.0, key_a, |_| Vec::new()).await
}

#[tokio::test]
async fn a_slow_capture_that_changes_and_then_holds_still_settles() {
    // Each frame takes longer than the second the window lasts on a fast
    // machine, and the change is still under way at the second frame, so
    // only a window that follows the capture's length sees the third.
    let result = act_on_scripted_frames(ScriptedFrameCapturer::placeholders(
        &[b"before", b"during", b"after"],
        Duration::from_millis(1_100),
    ))
    .await;

    assert_eq!(
        result.completion_evidence.frame_state,
        ApplicationFrameState::Settled,
        "{:?}",
        result.completion_evidence
    );
    assert!(!result.completion_evidence.settle_deadline_reached);
    assert_eq!(result.completion_evidence.frames_compared, Some(3));
}

#[tokio::test]
async fn an_act_records_one_observation_however_many_frames_it_samples() {
    // An observation is recorded, and accessibility read for it, once: for
    // the frame that is returned and not for each frame sampled before it.
    let cited = Cell::new(None);
    let result = act_on_scripted_frames_with(
        ScriptedFrameCapturer::placeholders(
            &[b"before", b"during", b"later", b"after"],
            Duration::from_millis(30),
        ),
        1.0,
        |observation| {
            cited.set(Some(observation.get()));
            key_a(observation)
        },
        |_| Vec::new(),
    )
    .await;

    assert!(result.completion_evidence.frames_compared > Some(3));
    let returned = result.observation.expect("the Act observed its result");
    assert_eq!(returned.id.get(), cited.get().unwrap() + 1);
}

fn png(image: &image::RgbaImage) -> Vec<u8> {
    let mut png = std::io::Cursor::new(Vec::new());
    image.write_to(&mut png, image::ImageFormat::Png).unwrap();
    png.into_inner()
}

const PAPER: image::Rgba<u8> = image::Rgba([250, 250, 250, 255]);
const INK: image::Rgba<u8> = image::Rgba([20, 20, 20, 255]);

/// A text field with `text` columns of ink in it and, after them, a caret
/// of `caret` columns: the first in full ink, any further ones in half.
fn text_field(text: u32, caret: u32) -> image::RgbaImage {
    let mut field = image::RgbaImage::from_pixel(240, 48, PAPER);
    for x in 8..8 + text {
        for y in 18..30 {
            if x % 4 != 0 {
                field.put_pixel(x, y, INK);
            }
        }
    }
    for column in 0..caret {
        let shade = if column == 0 {
            INK
        } else {
            image::Rgba([135, 135, 135, 255])
        };
        for y in 14..34 {
            field.put_pixel(8 + text + column, y, shade);
        }
    }
    field
}

/// Frames of a field that takes typed text, after which what follows the
/// text blinks, by turns `on` columns wide and `off`.
fn typed_text_then_blinking(on: u32, off: u32) -> Vec<image::RgbaImage> {
    let mut frames = vec![text_field(0, 1)];
    for blink in 0..60 {
        frames.push(text_field(40, if blink % 2 == 0 { on } else { off }));
    }
    frames
}

#[tokio::test]
async fn typed_text_settles_while_the_caret_after_it_blinks_and_its_change_holds() {
    let result = act_on_scripted_frames_with(
        ScriptedFrameCapturer::images(typed_text_then_blinking(1, 0)),
        1.0,
        key_a,
        frame_changed,
    )
    .await;

    assert_eq!(
        result.completion_evidence.frame_state,
        ApplicationFrameState::Settled,
        "{:?}",
        result.completion_evidence
    );
    assert!(!result.completion_evidence.settle_deadline_reached);
    assert_eq!(result.verification, [true]);
    assert_eq!(result.application_outcome, ApplicationOutcome::Completed);
}

#[tokio::test]
async fn typed_text_settles_while_a_red_caret_blinks_on_green() {
    // The two colours have the same sum of channels, so only the channels
    // themselves show the caret turning back.
    let frames = typed_text_then_blinking(1, 0)
        .into_iter()
        .map(|mut frame| {
            for pixel in frame.pixels_mut() {
                *pixel = if *pixel == PAPER {
                    image::Rgba([0, 250, 0, 255])
                } else {
                    image::Rgba([250, 0, 0, 255])
                };
            }
            frame
        })
        .collect();
    let result = act_on_scripted_frames_with(
        ScriptedFrameCapturer::images(frames),
        1.0,
        key_a,
        frame_changed,
    )
    .await;

    assert_eq!(
        result.completion_evidence.frame_state,
        ApplicationFrameState::Settled,
        "{:?}",
        result.completion_evidence
    );
    assert_eq!(result.application_outcome, ApplicationOutcome::Completed);
}

#[tokio::test]
async fn a_caret_by_turns_two_columns_and_one_settles() {
    let result = act_on_scripted_frames(ScriptedFrameCapturer::images(typed_text_then_blinking(
        2, 1,
    )))
    .await;

    assert_eq!(
        result.completion_evidence.frame_state,
        ApplicationFrameState::Settled,
        "{:?}",
        result.completion_evidence
    );
}

#[tokio::test]
async fn a_caret_five_pixels_wide_blinks_at_a_scale_of_two() {
    // Five physical pixels are less than three logical ones at a scale of
    // two, and more at a scale of one.
    let result = act_on_scripted_frames_with(
        ScriptedFrameCapturer::images(typed_text_then_blinking(5, 0)),
        2.0,
        key_a,
        |_| Vec::new(),
    )
    .await;

    assert_eq!(
        result.completion_evidence.frame_state,
        ApplicationFrameState::Settled,
        "{:?}",
        result.completion_evidence
    );
}

#[tokio::test]
async fn a_blink_wider_than_a_caret_keeps_the_frame_changing() {
    let result = act_on_scripted_frames(ScriptedFrameCapturer::images(typed_text_then_blinking(
        5, 0,
    )))
    .await;

    assert_eq!(
        result.completion_evidence.frame_state,
        ApplicationFrameState::Changing,
        "{:?}",
        result.completion_evidence
    );
    assert!(result.completion_evidence.settle_deadline_reached);
}

/// Frames of a field holding text whose caret, and nothing else, blinks
/// from the frame observed on.
fn only_the_caret_blinking() -> Vec<image::RgbaImage> {
    (0..80)
        .map(|blink| text_field(40, if blink % 2 == 0 { 1 } else { 0 }))
        .collect()
}

#[tokio::test]
async fn a_key_after_which_only_the_caret_blinks_leaves_the_frame_unchanged() {
    let result = act_on_scripted_frames_with(
        ScriptedFrameCapturer::images(only_the_caret_blinking()),
        1.0,
        key_a,
        frame_changed,
    )
    .await;

    assert_eq!(
        result.completion_evidence.frame_state,
        ApplicationFrameState::Unchanged,
        "{:?}",
        result.completion_evidence
    );
    assert!(result.completion_evidence.frames_compared > Some(1));
    assert_eq!(result.verification, [false]);
    assert_eq!(result.application_outcome, ApplicationOutcome::Failed);
}

#[tokio::test]
async fn a_caret_in_another_phase_at_the_end_is_no_frame_change() {
    // The caret is off in every frame after the one observed, so the frames
    // the predicate compares differ, and only their pixels show how little.
    let frames = vec![text_field(40, 1), text_field(40, 0)];
    let result = act_on_scripted_frames_with(
        ScriptedFrameCapturer::images(frames),
        1.0,
        key_a,
        frame_changed,
    )
    .await;

    assert_eq!(
        result.completion_evidence.frame_state,
        ApplicationFrameState::Unchanged,
        "{:?}",
        result.completion_evidence
    );
    assert_eq!(result.verification, [false]);
}

#[tokio::test]
async fn a_wait_for_a_frame_change_ends_when_text_follows_the_blinks() {
    let mut frames = only_the_caret_blinking();
    frames.truncate(6);
    frames.push(text_field(60, 1));
    let result = act_on_scripted_frames_with(
        ScriptedFrameCapturer::images(frames),
        1.0,
        |from| {
            vec![Action::Wait {
                predicate: Predicate::FrameChanged { from },
                timeout_ms: 30_000,
            }]
        },
        |_| Vec::new(),
    )
    .await;

    assert_eq!(result.receipts[0].status, ReceiptStatus::Executed);
    let shown = BASE64
        .decode(result.observation.unwrap().image.data_base64)
        .unwrap();
    let shown = image::load_from_memory(&shown).unwrap().into_rgba8();
    assert_eq!(*shown.get_pixel(61, 24), INK, "the wait ended on a blink");
}

/// A terminal showing `lines` of output, with a block cursor in the empty
/// cell after its prompt where `cursor` is set.
fn terminal(lines: u32, cursor: bool) -> image::RgbaImage {
    let mut frame = image::RgbaImage::from_pixel(240, 100, INK);
    for line in 0..=lines {
        for x in 2..8 {
            frame.put_pixel(x, 20 * line + 10, PAPER);
        }
    }
    if cursor {
        for x in 18..27 {
            for y in 20 * lines..20 * (lines + 1) {
                frame.put_pixel(x, y, PAPER);
            }
        }
    }
    frame
}

/// Frames of a terminal at its prompt, whose cursor alone changes, holding
/// each look for `held` frames.
fn only_the_block_cursor_blinking(
    lines: u32,
    held: usize,
) -> impl Iterator<Item = image::RgbaImage> {
    (0..80).map(move |frame| terminal(lines, frame / held % 2 == 1))
}

#[tokio::test]
async fn a_key_after_which_only_a_block_cursor_blinks_changes_nothing_shown() {
    // The frame acted on shows the cursor.
    let frames = only_the_block_cursor_blinking(0, 8).skip(8).collect();
    let result = act_on_scripted_frames_with(
        ScriptedFrameCapturer::images(frames),
        1.0,
        key_a,
        frame_changed,
    )
    .await;

    // Each look holds for about half a second, as kitty's and Alacritty's do,
    // which is longer than a changed frame must to be settled. The
    // script moves the pointer at every frame, which is all that did change.
    assert_eq!(
        result.completion_evidence.frame_state,
        ApplicationFrameState::CursorOnly,
        "{:?}",
        result.completion_evidence
    );
    assert_eq!(result.verification, [false]);
    assert_ne!(result.application_outcome, ApplicationOutcome::Completed);
}

#[tokio::test]
async fn a_command_run_in_a_terminal_settles_while_its_block_cursor_blinks() {
    // Each look holds for less than a changed frame must to be settled, so
    // the frames never hold still for long enough.
    let frames = std::iter::once(terminal(0, true))
        .chain(only_the_block_cursor_blinking(2, 2))
        .collect();
    let result = act_on_scripted_frames_with(
        ScriptedFrameCapturer::images(frames),
        1.0,
        key_a,
        frame_changed,
    )
    .await;

    assert_eq!(
        result.completion_evidence.frame_state,
        ApplicationFrameState::Settled,
        "{:?}",
        result.completion_evidence
    );
    assert_eq!(result.application_outcome, ApplicationOutcome::Completed);
}

#[tokio::test]
async fn a_cursor_blinking_where_the_cited_frame_shows_none_settles_nothing() {
    // The frame acted on catches the cursor off, so it may have been in the
    // cell all along or have come there with a space that was typed.
    let result = act_on_scripted_frames_with(
        ScriptedFrameCapturer::images(only_the_block_cursor_blinking(0, 8).collect()),
        1.0,
        key_a,
        frame_changed,
    )
    .await;

    assert_eq!(
        result.completion_evidence.frame_state,
        ApplicationFrameState::Changing,
        "{:?}",
        result.completion_evidence
    );
    assert_eq!(result.application_outcome, ApplicationOutcome::Inconclusive);
    assert_eq!(result.stop_reason, StopReason::Completed);
}

#[tokio::test]
async fn a_cursor_blinking_where_an_older_frame_shows_none_concludes_nothing() {
    // Something wide came and went first, so the frame itself settles.
    let mut frames = vec![terminal(0, false), terminal(2, false), terminal(2, false)];
    frames.extend((0..80).map(|frame| terminal(0, frame / 8 % 2 == 0)));
    let result = act_on_scripted_frames_with(
        ScriptedFrameCapturer::images(frames),
        1.0,
        key_a,
        frame_changed,
    )
    .await;

    assert_eq!(result.verification, [false]);
    assert_eq!(
        result.application_outcome,
        ApplicationOutcome::Inconclusive,
        "{:?}",
        result.completion_evidence
    );
}

/// A bar 30 pixels tall and `width` wide in an empty frame.
fn flat_bar(width: u32) -> image::RgbaImage {
    let mut frame = image::RgbaImage::from_pixel(240, 100, PAPER);
    for x in 10..10 + width {
        for y in 20..50 {
            frame.put_pixel(x, y, INK);
        }
    }
    frame
}

/// Pairs of frames that differ in one flat cell, drawn, grown or cleared.
fn flat_changes() -> [[image::RgbaImage; 2]; 4] {
    [
        [terminal(0, false), terminal(0, true)],
        [terminal(0, true), terminal(0, false)],
        [flat_bar(40), flat_bar(60)],
        [flat_bar(60), flat_bar(40)],
    ]
}

#[tokio::test]
async fn a_flat_cell_changed_once_settles_as_a_change() {
    for frames in flat_changes() {
        assert_settles_as_a_change(frames.to_vec(), Duration::from_millis(30)).await;
    }
}

/// `frame` with a text caret drawn on it where `caret` is set.
fn with_caret(mut frame: image::RgbaImage, caret: bool) -> image::RgbaImage {
    if caret {
        for y in 60..80 {
            frame.put_pixel(150, y, INK);
        }
    }
    frame
}

#[tokio::test]
async fn a_flat_cell_changed_once_settles_while_a_caret_blinks_elsewhere() {
    for (from, to) in [(40, 60), (60, 40)] {
        for changed_at in [1, 6] {
            let frames = (0..90)
                .map(|frame| {
                    let width = if frame < changed_at { from } else { to };
                    with_caret(flat_bar(width), (frame + 3) / 9 % 2 == 0)
                })
                .collect();
            assert_settles_as_a_change(frames, Duration::from_millis(30)).await;
        }
    }
}

#[tokio::test]
async fn a_flat_cell_changed_during_a_gtk_carets_blink_settles() {
    // GTK shows its caret for 0.8 seconds of each 1.2.
    for (changed_at, phase) in [(10, 16), (16, 2), (16, 10)] {
        let frames = (0..90)
            .map(|frame| {
                let width = if frame < changed_at { 40 } else { 60 };
                with_caret(flat_bar(width), (frame + phase) % 24 < 16)
            })
            .collect();
        assert_settles_as_a_change(frames, Duration::from_millis(30)).await;
    }
}

#[tokio::test]
async fn a_flat_cell_first_seen_changed_in_the_last_frame_of_the_look_settles() {
    for (capture, changed_at) in [(100, 9), (350, 3)] {
        for (from, to) in [(40, 60), (60, 40)] {
            let mut frames = vec![flat_bar(from); changed_at];
            frames.push(flat_bar(to));
            assert_settles_as_a_change(frames, Duration::from_millis(capture)).await;
        }
    }
}

#[tokio::test]
async fn a_flat_cell_changed_after_a_narrow_step_settles() {
    for widths in [[60, 58, 40], [40, 42, 60]] {
        let frames = widths.map(flat_bar).to_vec();
        assert_settles_as_a_change(frames, Duration::from_millis(30)).await;
    }
}

#[tokio::test]
async fn a_flat_cell_changed_once_settles_on_slow_captures() {
    let [drawn, ..] = flat_changes();
    assert_settles_as_a_change(drawn.to_vec(), Duration::from_millis(500)).await;
}

async fn assert_settles_as_a_change(frames: Vec<image::RgbaImage>, capture: Duration) {
    let mut capturer = ScriptedFrameCapturer::images(frames);
    capturer.capture = capture;
    let result = act_on_scripted_frames_with(capturer, 1.0, key_a, frame_changed).await;

    assert_eq!(
        result.completion_evidence.frame_state,
        ApplicationFrameState::Settled,
        "{:?}",
        result.completion_evidence
    );
    assert!(!result.completion_evidence.settle_deadline_reached);
    assert_eq!(result.verification, [true]);
    assert_eq!(result.application_outcome, ApplicationOutcome::Completed);
}

#[tokio::test]
async fn a_wait_for_a_frame_change_is_met_by_a_flat_cell_that_stays() {
    for frames in flat_changes() {
        // The timeout is shorter than a cursor's look can last.
        let result = act_on_scripted_frames_with(
            ScriptedFrameCapturer::images(frames.to_vec()),
            1.0,
            |from| vec![frame_change_wait(from, 300)],
            |_| Vec::new(),
        )
        .await;

        assert_eq!(result.receipts[0].status, ReceiptStatus::Executed);
        assert_eq!(result.receipts[0].predicate_result, Some(true));
    }
}

#[tokio::test]
async fn a_wait_for_a_frame_change_is_not_met_by_a_block_cursors_blink() {
    for shown_first in [false, true] {
        let frames = only_the_block_cursor_blinking(0, 8)
            .skip(if shown_first { 8 } else { 0 })
            .collect();
        let result = act_on_scripted_frames_with(
            ScriptedFrameCapturer::images(frames),
            1.0,
            |from| vec![frame_change_wait(from, 1_500)],
            |_| Vec::new(),
        )
        .await;

        assert_eq!(result.stop_reason, StopReason::WaitFailed);
        assert_eq!(result.application_outcome, ApplicationOutcome::Inconclusive);
    }
}

fn frame_change_wait(from: waldo_protocol::ObservationId, timeout_ms: u32) -> Action {
    Action::Wait {
        predicate: Predicate::FrameChanged { from },
        timeout_ms,
    }
}

#[tokio::test]
async fn a_wait_for_a_frame_change_is_not_met_by_a_caret_blink() {
    let result = act_on_scripted_frames_with(
        ScriptedFrameCapturer::images(only_the_caret_blinking()),
        1.0,
        |from| {
            vec![
                Action::KeyChord {
                    keys: vec!["a".into()],
                },
                Action::Wait {
                    predicate: Predicate::FrameChanged { from },
                    timeout_ms: 300,
                },
            ]
        },
        |_| Vec::new(),
    )
    .await;

    assert_eq!(result.stop_reason, StopReason::WaitFailed);
    assert_eq!(result.receipts[1].status, ReceiptStatus::Failed);
    assert_ne!(result.application_outcome, ApplicationOutcome::Completed);
}

#[tokio::test]
async fn typed_text_beside_a_line_whose_colour_keeps_moving_keeps_the_frame_changing() {
    // The line is one pixel wide and changes in the same pixels at every
    // frame, darker each time, and never turns back as a caret does.
    let mut frames = vec![text_field(0, 0)];
    frames.extend((0..60u8).map(|step| {
        let mut frame = text_field(40, 0);
        let shade = 30 + 2 * step;
        for y in 4..44 {
            frame.put_pixel(200, y, image::Rgba([shade, shade, shade, 255]));
        }
        frame
    }));
    let result = act_on_scripted_frames_with(
        ScriptedFrameCapturer::images(frames),
        1.0,
        key_a,
        frame_changed,
    )
    .await;

    assert_eq!(
        result.completion_evidence.frame_state,
        ApplicationFrameState::Changing,
        "{:?}",
        result.completion_evidence
    );
    assert!(result.completion_evidence.settle_deadline_reached);
    assert_eq!(result.application_outcome, ApplicationOutcome::Inconclusive);
}

#[tokio::test]
async fn a_key_after_which_a_caret_blinks_by_turns_one_column_and_two_leaves_the_frame_unchanged() {
    let frames = [0, 1, 0, 2]
        .into_iter()
        .cycle()
        .take(80)
        .map(|caret| text_field(40, caret))
        .collect();
    let result = act_on_scripted_frames_with(
        ScriptedFrameCapturer::images(frames),
        1.0,
        key_a,
        frame_changed,
    )
    .await;

    assert_eq!(
        result.completion_evidence.frame_state,
        ApplicationFrameState::Unchanged,
        "{:?}",
        result.completion_evidence
    );
    assert_eq!(result.verification, [false]);
    assert_eq!(result.application_outcome, ApplicationOutcome::Failed);
}

#[tokio::test]
async fn text_that_grows_a_sliver_at_a_time_keeps_the_frame_changing() {
    // Each frame adds two columns of text and draws no caret, so every
    // difference is as narrow as a caret but reaches new pixels.
    let mut frames = vec![text_field(0, 0)];
    frames.extend((40..160).step_by(2).map(|text| text_field(text, 0)));
    let result = act_on_scripted_frames(ScriptedFrameCapturer::images(frames)).await;

    assert_eq!(
        result.completion_evidence.frame_state,
        ApplicationFrameState::Changing,
        "{:?}",
        result.completion_evidence
    );
    assert!(result.completion_evidence.settle_deadline_reached);
}

#[tokio::test]
async fn a_fill_one_pixel_wide_that_grows_up_a_track_keeps_the_frame_changing() {
    // The fill grows a pixel up its track at every frame, in one column
    // and in the rows above the last it reached.
    let frames = (0..48)
        .map(|filled| {
            let mut track = image::RgbaImage::from_pixel(240, 48, PAPER);
            for y in 47 - filled..48 {
                track.put_pixel(120, y, INK);
            }
            track
        })
        .collect();
    let result = act_on_scripted_frames_with(
        ScriptedFrameCapturer::images(frames),
        1.0,
        key_a,
        frame_changed,
    )
    .await;

    assert_eq!(
        result.completion_evidence.frame_state,
        ApplicationFrameState::Changing,
        "{:?}",
        result.completion_evidence
    );
    assert!(result.completion_evidence.settle_deadline_reached);
    assert_eq!(result.application_outcome, ApplicationOutcome::Inconclusive);
}

/// Observes the live desktop's output DP-1 and returns the observation.
async fn observe_live_output(
    client: &mut ControllerClient,
    request_id: u64,
) -> waldo_protocol::ObservationId {
    let observed = client
        .request(&ClientMessage::Observe {
            request_id: RequestId::new(request_id),
            request: ObserveRequest {
                source: SourceSelector::Output {
                    output_id: OutputId("DP-1".into()),
                },
                continue_from: None,
                include_accessibility: false,
                accessibility_window: None,
                desktop: Some(DesktopSelector::Live {}),
            },
        })
        .await
        .unwrap();
    let ServerMessage::Observed { observation, .. } = observed else {
        panic!("test observation failed: {observed:?}")
    };
    observation.id
}

#[tokio::test]
async fn a_frame_change_is_refused_against_an_observation_too_old_to_keep_its_pixels() {
    let path = test_socket();
    let service = ControllerService::bind_with_all_backends(
        &path,
        Duration::from_secs(30),
        Arc::new(FixedInspector),
        Arc::new(FixedCapturer),
        Arc::new(SuccessfulExecutor),
    )
    .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let mut client = ControllerClient::connect(&path, ClientId::new("test-cli").unwrap())
        .await
        .unwrap();
    let mut other = ControllerClient::connect(&path, ClientId::new("other-cli").unwrap())
        .await
        .unwrap();
    let oldest = observe_live_output(&mut client, 10).await;
    // Another connection's observations take none of this one's pixels.
    for request in 0..9 {
        observe_live_output(&mut other, 20 + request).await;
    }
    let kept = client
        .request(&ClientMessage::Act {
            request_id: RequestId::new(29),
            request: waldo_protocol::ActRequest {
                observation_id: oldest,
                actions: Vec::new(),
                verification: vec![Predicate::FrameChanged { from: oldest }],
            },
        })
        .await
        .unwrap();
    assert!(
        matches!(kept, ServerMessage::Acted { .. }),
        "another connection's observations took this one's pixels: {kept:?}"
    );
    // Eight more of its own, so that the first is no longer among the
    // eight newest that keep their pixels.
    let mut newest = oldest;
    for request in 0..8 {
        newest = observe_live_output(&mut client, 40 + request).await;
    }
    let verified = waldo_protocol::ActRequest {
        observation_id: newest,
        actions: vec![Action::Key {
            key: "a".into(),
            state: waldo_protocol::InputState::Pressed,
        }],
        verification: vec![Predicate::FrameChanged { from: oldest }],
    };
    // An action before the wait: a refusal that came only once it had run
    // would be an Acted result, not an error.
    let waited = waldo_protocol::ActRequest {
        observation_id: newest,
        actions: vec![
            Action::Key {
                key: "a".into(),
                state: waldo_protocol::InputState::Pressed,
            },
            Action::Wait {
                predicate: Predicate::FrameChanged { from: oldest },
                timeout_ms: 100,
            },
        ],
        verification: Vec::new(),
    };

    for (request, act) in [verified, waited].into_iter().enumerate() {
        let refused = client
            .request(&ClientMessage::Act {
                request_id: RequestId::new(30 + request as u64),
                request: act,
            })
            .await
            .unwrap();
        let ServerMessage::Error { error, .. } = refused else {
            panic!("the frame change was not refused: {refused:?}")
        };
        assert_eq!(error.code, ErrorCode::StaleObservation);
        assert!(error.message.contains("too old"), "{}", error.message);
    }

    drop(client);
    shutdown_tx.send(()).unwrap();
    task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

async fn wait_and_capture_batch(
    slow_first_sample: bool,
    verification: Vec<Predicate>,
) -> ActResult {
    let path = test_socket();
    let capturer = Arc::new(DifferentCropCapturer {
        crops: AtomicUsize::new(0),
        slow_first_sample,
    });
    let service = ControllerService::bind_with_all_backends(
        &path,
        Duration::from_secs(30),
        Arc::new(FixedInspector),
        capturer.clone(),
        Arc::new(SuccessfulExecutor),
    )
    .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let mut client = ControllerClient::connect(&path, ClientId::new("wait-capture-test").unwrap())
        .await
        .unwrap();
    let observed = client
        .request(&ClientMessage::Observe {
            request_id: RequestId::new(2),
            request: ObserveRequest {
                source: SourceSelector::Output {
                    output_id: OutputId("DP-1".into()),
                },
                continue_from: None,
                include_accessibility: false,
                accessibility_window: None,
                desktop: Some(DesktopSelector::Live {}),
            },
        })
        .await
        .unwrap();
    let ServerMessage::Observed { observation, .. } = observed else {
        panic!("test observation failed")
    };
    let region = LogicalRect {
        origin: LogicalPoint { x: 10.0, y: 20.0 },
        width: 100.0,
        height: 80.0,
    };
    let acted = client
        .request(&ClientMessage::Act {
            request_id: RequestId::new(3),
            request: waldo_protocol::ActRequest {
                observation_id: observation.id,
                actions: vec![
                    Action::KeyChord {
                        keys: vec!["Return".into()],
                    },
                    Action::Wait {
                        predicate: Predicate::ProcessExited { pid: u32::MAX },
                        timeout_ms: 0,
                    },
                    Action::Capture {
                        source: SourceSelector::Region {
                            output_id: OutputId("DP-1".into()),
                            region,
                        },
                    },
                ],
                verification,
            },
        })
        .await
        .unwrap();
    let ServerMessage::Acted { result, .. } = acted else {
        panic!("wait/capture batch did not return an Act result")
    };

    let captured = result.observation.as_ref().unwrap();
    // One pair of reads belongs to the Capture action. Of the later pairs,
    // the first gives this source its baseline and each subsequent pair counts.
    let crop_reads = capturer.crops.load(Ordering::SeqCst);
    let sampled_frames = crop_reads / 2 - 1;
    assert!(sampled_frames >= 2, "expected a baseline and a comparison");
    assert_eq!(
        result.completion_evidence.frames_compared,
        Some(u32::try_from(sampled_frames - 1).unwrap())
    );
    assert_eq!(captured.captured_at_unix_ms, (crop_reads - 2) as u64);
    assert_eq!(
        captured.source,
        SourceSelector::Region {
            output_id: OutputId("DP-1".into()),
            region,
        }
    );

    drop(client);
    shutdown_tx.send(()).unwrap();
    task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(path.parent().unwrap());
    result
}

#[tokio::test]
async fn final_wait_reports_its_receipt_and_explicit_verification_still_runs() {
    let path = test_socket();
    let service = ControllerService::bind_with_all_backends(
        &path,
        Duration::from_secs(30),
        Arc::new(FixedInspector),
        Arc::new(FixedCapturer),
        Arc::new(SuccessfulExecutor),
    )
    .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let mut client = ControllerClient::connect(&path, ClientId::new("failed-wait-test").unwrap())
        .await
        .unwrap();
    let observed = client
        .request(&ClientMessage::Observe {
            request_id: RequestId::new(2),
            request: ObserveRequest {
                source: SourceSelector::Output {
                    output_id: OutputId("DP-1".into()),
                },
                continue_from: None,
                include_accessibility: false,
                accessibility_window: None,
                desktop: Some(DesktopSelector::Live {}),
            },
        })
        .await
        .unwrap();
    let ServerMessage::Observed { observation, .. } = observed else {
        panic!("test observation failed")
    };
    let acted = client
        .request(&ClientMessage::Act {
            request_id: RequestId::new(3),
            request: waldo_protocol::ActRequest {
                observation_id: observation.id,
                actions: vec![Action::Wait {
                    predicate: Predicate::ProcessExited {
                        pid: std::process::id(),
                    },
                    timeout_ms: 0,
                }],
                verification: Vec::new(),
            },
        })
        .await
        .unwrap();
    let ServerMessage::Acted { result, .. } = acted else {
        panic!("failed wait did not return an Act result")
    };

    assert_eq!(result.stop_reason, StopReason::WaitFailed);
    assert_eq!(result.application_outcome, ApplicationOutcome::Inconclusive);
    assert_eq!(result.receipts[0].predicate_result, Some(false));
    assert_eq!(
        result.receipts[0].error.as_ref().unwrap().code,
        ErrorCode::WaitFailed
    );

    let acted = client
        .request(&ClientMessage::Act {
            request_id: RequestId::new(4),
            request: waldo_protocol::ActRequest {
                observation_id: observation.id,
                actions: vec![Action::Wait {
                    predicate: Predicate::FocusedWindow {
                        window_id: WindowId("41".into()),
                    },
                    timeout_ms: 0,
                }],
                verification: Vec::new(),
            },
        })
        .await
        .unwrap();
    let ServerMessage::Acted { result, .. } = acted else {
        panic!("successful wait did not return an Act result")
    };
    assert_eq!(result.stop_reason, StopReason::Completed);
    assert_eq!(result.receipts[0].predicate_result, Some(true));
    assert_eq!(result.application_outcome, ApplicationOutcome::Completed);
    assert_eq!(result.completion_evidence.frames_compared, Some(0));
    assert!(!result.completion_evidence.settle_deadline_reached);

    let acted = client
        .request(&ClientMessage::Act {
            request_id: RequestId::new(5),
            request: waldo_protocol::ActRequest {
                observation_id: observation.id,
                actions: vec![Action::Wait {
                    predicate: Predicate::FocusedWindow {
                        window_id: WindowId("41".into()),
                    },
                    timeout_ms: 0,
                }],
                verification: vec![Predicate::WindowExists {
                    window_id: WindowId("missing-window".into()),
                }],
            },
        })
        .await
        .unwrap();
    let ServerMessage::Acted { result, .. } = acted else {
        panic!("wait with verification did not return an Act result")
    };
    assert_eq!(result.receipts[0].status, ReceiptStatus::Executed);
    assert_eq!(result.receipts[0].predicate_result, Some(true));
    assert_eq!(result.verification, vec![false]);
    assert_eq!(result.stop_reason, StopReason::VerificationFailed);
    assert_eq!(result.application_outcome, ApplicationOutcome::Failed);
    assert_eq!(
        result.completion_error.unwrap().code,
        ErrorCode::VerificationFailed
    );
    assert_eq!(
        result.completion_evidence.verification_agreement,
        EvidenceAgreement::Agreed
    );

    drop(client);
    shutdown_tx.send(()).unwrap();
    task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn a_refused_pointer_action_returns_one_fresh_observation_without_stop() {
    #[derive(Default)]
    struct RefusePath {
        captures: AtomicUsize,
        refused: AtomicBool,
    }

    impl RefusePath {
        fn capture(&self, output: &str, after_refusal: &[u8]) -> Result<Capture, CaptureError> {
            self.captures.fetch_add(1, Ordering::SeqCst);
            let mut capture = FixedCapturer.capture_output(output)?;
            capture.png = if self.refused.load(Ordering::SeqCst) {
                after_refusal.to_vec()
            } else {
                b"before refusal".to_vec()
            };
            Ok(capture)
        }
    }

    impl ScreenCapturer for RefusePath {
        fn available(&self) -> bool {
            true
        }

        fn capture_output(&self, output: &str) -> Result<Capture, CaptureError> {
            self.capture(output, b"after refusal with cursor")
        }

        fn capture_application_output(&self, output: &str) -> Result<Capture, CaptureError> {
            self.capture(output, b"after refusal without cursor")
        }

        fn capture_region(
            &self,
            output: &str,
            _x: i32,
            _y: i32,
            _width: i32,
            _height: i32,
        ) -> Result<Capture, CaptureError> {
            self.capture_output(output)
        }
    }

    impl ActionExecutor for RefusePath {
        fn execute(
            &self,
            action: &Action,
            _cancellation: &ExecutionToken,
        ) -> Result<ActionExecution, ActionExecutionFailure> {
            if matches!(action, Action::PointerPath { .. }) {
                self.refused.store(true, Ordering::SeqCst);
                return Err(ActionExecutionFailure::not_executed(
                    ProtocolError::invalid_request(
                        "a pointer drag cannot cross an output boundary",
                    ),
                ));
            }
            Ok(ActionRoute::VirtualPointer.into())
        }
    }

    let path = test_socket();
    let fixture = Arc::new(RefusePath::default());
    let service = ControllerService::bind_with_all_backends(
        &path,
        Duration::from_secs(30),
        Arc::new(FixedInspector),
        fixture.clone(),
        fixture.clone(),
    )
    .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let mut stream = start_act(&path, "refused-pointer-path", |_| {
        let position = LogicalPoint { x: 300.0, y: 400.0 };
        let button = |state| Action::PointerButton {
            button: waldo_protocol::PointerButton::Primary,
            state,
        };
        vec![
            Action::PointerMoveAbsolute { position },
            button(waldo_protocol::InputState::Pressed),
            Action::PointerPath {
                points: vec![position],
                duration_ms: 20_000,
            },
            button(waldo_protocol::InputState::Released),
        ]
    })
    .await;
    let response = tokio::time::timeout(Duration::from_secs(30), read_message(&mut stream))
        .await
        .expect("refused batch did not return")
        .unwrap();
    let ServerMessage::Acted { result, .. } = response else {
        panic!("Act failed: {response:?}");
    };
    assert_eq!(result.stop_reason, StopReason::ExecutionFailed);
    assert_eq!(
        result
            .receipts
            .iter()
            .map(|receipt| receipt.status)
            .collect::<Vec<_>>(),
        [
            ReceiptStatus::Executed,
            ReceiptStatus::Executed,
            ReceiptStatus::Failed,
            ReceiptStatus::NotExecuted,
        ]
    );
    assert_eq!(
        result.receipts[2].error.as_ref().unwrap().code,
        ErrorCode::InvalidRequest
    );
    assert_eq!(result.first_not_executed, Some(2));
    let observation = result
        .observation
        .expect("refusal must return an observation");
    assert_eq!(
        BASE64.decode(&observation.image.data_base64).unwrap(),
        b"after refusal with cursor",
        "the returned image must be the post-action frame with the cursor"
    );
    assert_eq!(result.completion_evidence.frames_compared, Some(0));
    assert!(!result.completion_evidence.settle_deadline_reached);
    // One Observe and one post-action observation, each with and without the cursor.
    assert_eq!(fixture.captures.load(Ordering::SeqCst), 4);

    drop(stream);
    shutdown_tx.send(()).unwrap();
    task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn final_capture_failure_preserves_receipts_for_executed_actions() {
    let path = test_socket();
    let service = ControllerService::bind_with_all_backends(
        &path,
        Duration::from_secs(30),
        Arc::new(FixedInspector),
        Arc::new(FailingFinalCapturer {
            calls: AtomicUsize::new(0),
        }),
        Arc::new(SuccessfulExecutor),
    )
    .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let mut client = ControllerClient::connect(&path, ClientId::new("receipt-test").unwrap())
        .await
        .unwrap();
    let observed = client
        .request(&ClientMessage::Observe {
            request_id: RequestId::new(2),
            request: ObserveRequest {
                source: SourceSelector::Output {
                    output_id: OutputId("DP-1".into()),
                },
                continue_from: None,
                include_accessibility: false,
                accessibility_window: None,
                desktop: Some(DesktopSelector::Live {}),
            },
        })
        .await
        .unwrap();
    let ServerMessage::Observed { observation, .. } = observed else {
        panic!("test observation failed")
    };
    let acted = client
        .request(&ClientMessage::Act {
            request_id: RequestId::new(3),
            request: waldo_protocol::ActRequest {
                observation_id: observation.id,
                actions: vec![Action::Capture {
                    source: observation.source,
                }],
                verification: Vec::new(),
            },
        })
        .await
        .unwrap();
    let ServerMessage::Acted { result, .. } = acted else {
        panic!("Act did not preserve its result")
    };

    assert_eq!(
        result.receipts[0].status,
        waldo_protocol::ReceiptStatus::Executed
    );
    assert_eq!(result.observation, None);
    assert_eq!(
        result.completion_error.as_ref().unwrap().code,
        ErrorCode::BackendFailure
    );
    assert_eq!(result.stop_reason, StopReason::ExecutionFailed);

    drop(client);
    shutdown_tx.send(()).unwrap();
    task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn service_queries_enforce_the_configured_idle_lease_expiry() {
    let path = test_socket();
    let releases = Arc::new(AtomicUsize::new(0));
    let service = ControllerService::bind_with_all_backends(
        &path,
        Duration::ZERO,
        Arc::new(FixedInspector),
        Arc::new(FixedCapturer),
        Arc::new(ReleaseTrackingExecutor {
            releases: Arc::clone(&releases),
        }),
    )
    .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let mut client = ControllerClient::connect(&path, ClientId::new("expiry-test").unwrap())
        .await
        .unwrap();
    let observed = client
        .request(&ClientMessage::Observe {
            request_id: RequestId::new(2),
            request: ObserveRequest {
                source: SourceSelector::Output {
                    output_id: OutputId("DP-1".into()),
                },
                continue_from: None,
                include_accessibility: false,
                accessibility_window: None,
                desktop: Some(DesktopSelector::Live {}),
            },
        })
        .await
        .unwrap();
    let ServerMessage::Observed { observation, .. } = observed else {
        panic!("test observation failed")
    };
    let acted = client
        .request(&ClientMessage::Act {
            request_id: RequestId::new(3),
            request: waldo_protocol::ActRequest {
                observation_id: observation.id,
                actions: Vec::new(),
                verification: Vec::new(),
            },
        })
        .await
        .unwrap();
    assert!(matches!(acted, ServerMessage::Acted { .. }));

    let queried = client
        .request(&ClientMessage::Query {
            request_id: RequestId::new(4),
            request: QueryRequest {
                include_windows: false,
                desktop: Some(DesktopSelector::Live {}),
            },
        })
        .await
        .unwrap();
    let ServerMessage::Queried { result, .. } = queried else {
        panic!("controller did not return lease state")
    };
    assert_eq!(result.driving_session, None);
    assert!(
        releases.load(Ordering::SeqCst) >= 1,
        "idle lease expiry must release backend-held input"
    );

    drop(client);
    shutdown_tx.send(()).unwrap();
    task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

/// An executor whose cleanup leaves the operator's clipboard unrestored.
struct UnrestoredCleanupExecutor;

impl ActionExecutor for UnrestoredCleanupExecutor {
    fn execute(
        &self,
        _action: &Action,
        _cancellation: &ExecutionToken,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        Ok(ActionRoute::NiriIpc.into())
    }

    fn release_all(&self) -> Option<String> {
        Some("clipboard restoration failed".into())
    }
}

/// Holds its first action past cancellation until the test lets it finish,
/// and loses the first device before its release can be confirmed.
struct HeldCancellationExecutor {
    started: mpsc::Sender<()>,
    cancelled: mpsc::Sender<()>,
    proceed: Mutex<mpsc::Receiver<()>>,
    held: AtomicBool,
    released: AtomicBool,
}

impl ActionExecutor for HeldCancellationExecutor {
    fn execute(
        &self,
        _action: &Action,
        cancellation: &ExecutionToken,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        if !self.held.swap(true, Ordering::SeqCst) {
            let _ = self.started.send(());
            while !cancellation.is_cancelled() {
                std::thread::sleep(Duration::from_millis(2));
            }
            let _ = self.cancelled.send(());
            let _ = self.proceed.lock().unwrap().recv();
        }
        Ok(ActionRoute::NiriIpc.into())
    }

    fn release_for_lease_end(&self) -> BackendCleanup {
        BackendCleanup {
            keyboard: (!self.released.swap(true, Ordering::SeqCst))
                .then(|| "keys may still be held".into()),
            ..BackendCleanup::default()
        }
    }
}

#[tokio::test]
async fn a_failed_handover_leaves_the_session_executable_and_reports_its_cleanup() {
    let path = test_socket();
    let (started_tx, started_rx) = mpsc::channel();
    let (cancelled_tx, cancelled_rx) = mpsc::channel();
    let (proceed_tx, proceed_rx) = mpsc::channel();
    let service = ControllerService::bind_with_all_backends(
        &path,
        Duration::from_secs(30),
        Arc::new(FixedInspector),
        Arc::new(FixedCapturer),
        Arc::new(HeldCancellationExecutor {
            started: started_tx,
            cancelled: cancelled_tx,
            proceed: Mutex::new(proceed_rx),
            held: AtomicBool::new(false),
            released: AtomicBool::new(false),
        }),
    )
    .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let mut target = tokio::net::UnixStream::connect(&path).await.unwrap();
    write_message(
        &mut target,
        &ClientMessage::Hello {
            request_id: RequestId::new(1),
            schema_major: SCHEMA_MAJOR_VERSION,
            client_id: ClientId::new("handover-target").unwrap(),
        },
    )
    .await
    .unwrap();
    let ServerMessage::Connected {
        connection_id: target_id,
        ..
    } = read_message(&mut target).await.unwrap()
    else {
        panic!("the target must connect")
    };
    let mut owner = connect_and_start_blocking_act(&path, "handover-owner").await;
    tokio::task::spawn_blocking(move || started_rx.recv_timeout(Duration::from_secs(30)))
        .await
        .unwrap()
        .expect("the batch must start executing");

    write_message(
        &mut owner,
        &ClientMessage::Handover {
            request_id: RequestId::new(4),
            request: HandoverRequest {
                target: target_id,
                desktop: None,
            },
        },
    )
    .await
    .unwrap();
    // The handover has validated the target and begun cleanup once it
    // cancels the running batch.
    tokio::task::spawn_blocking(move || cancelled_rx.recv_timeout(Duration::from_secs(30)))
        .await
        .unwrap()
        .expect("the handover must cancel the running batch");
    // The target leaves while cleanup runs, so the handover then fails. The
    // controller forgets a connection that holds no lease before closing
    // its side.
    target.shutdown().await.unwrap();
    let mut rest = Vec::new();
    tokio::time::timeout(Duration::from_secs(30), target.read_to_end(&mut rest))
        .await
        .expect("the controller must close the departed target")
        .unwrap();
    proceed_tx.send(()).unwrap();

    let mut handover_error = None;
    for _ in 0..2 {
        let response: ServerMessage =
            tokio::time::timeout(Duration::from_secs(30), read_message(&mut owner))
                .await
                .expect("the batch and the handover must both answer")
                .unwrap();
        if let ServerMessage::Error {
            request_id: Some(request_id),
            error,
        } = response
            && request_id == RequestId::new(4)
        {
            handover_error = Some(error);
        }
    }
    let error = handover_error.expect("the handover to a departed target must fail");
    assert_eq!(error.code, ErrorCode::UnknownConnection);
    assert!(
        error.message.contains("keys may still be held"),
        "the failed handover must keep its cleanup limitation: {}",
        error.message
    );

    write_message(
        &mut owner,
        &ClientMessage::Observe {
            request_id: RequestId::new(5),
            request: ObserveRequest {
                source: SourceSelector::Output {
                    output_id: OutputId("DP-1".into()),
                },
                continue_from: None,
                include_accessibility: false,
                accessibility_window: None,
                desktop: Some(DesktopSelector::Live {}),
            },
        },
    )
    .await
    .unwrap();
    let ServerMessage::Observed { observation, .. } = read_message(&mut owner).await.unwrap()
    else {
        panic!("test observation failed")
    };
    write_message(
        &mut owner,
        &ClientMessage::Act {
            request_id: RequestId::new(6),
            request: waldo_protocol::ActRequest {
                observation_id: observation.id,
                actions: Vec::new(),
                verification: Vec::new(),
            },
        },
    )
    .await
    .unwrap();
    let acted: ServerMessage =
        tokio::time::timeout(Duration::from_secs(30), read_message(&mut owner))
            .await
            .expect("the session must answer an Act after the failed handover")
            .unwrap();
    let ServerMessage::Acted { result, .. } = acted else {
        panic!("the session must execute after the failed handover: {acted:?}");
    };
    write_message(
        &mut owner,
        &ClientMessage::Stop {
            request_id: RequestId::new(7),
            request: StopRequest::default(),
        },
    )
    .await
    .unwrap();
    let stopped: ServerMessage =
        tokio::time::timeout(Duration::from_secs(30), read_message(&mut owner))
            .await
            .expect("Stop must answer after the failed handover")
            .unwrap();
    let ServerMessage::Stopped {
        result: stopped, ..
    } = stopped
    else {
        panic!("Stop failed: {stopped:?}");
    };
    assert_eq!(
        stopped.released_sessions[0].driving_session,
        result.driving_session
    );
    assert_eq!(
        stopped.cleanup_limitation.as_deref(),
        Some("keys may still be held")
    );

    drop(owner);
    shutdown_tx.send(()).unwrap();
    task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

/// Holds Shift through an Act on a virtual keyboard whose compositor
/// records what it is sent, optionally cuts the keyboard's transport, and
/// returns Stop's `cleanup_limitation` with the keys the compositor had read
/// as the Stop answered, before the lease's client, the service or the
/// keyboard itself went, each of which releases keys too.
async fn stop_after_holding_shift(
    disconnect: bool,
) -> (
    Option<String>,
    Vec<waldo_virtual_keyboard::scripted::SentInput>,
    u32,
) {
    use waldo_virtual_keyboard::scripted::ScriptedKeyboard;

    let keyboard = ScriptedKeyboard::start("us");
    let shift = keyboard.keycode("shift");
    let path = test_socket();
    let service = ControllerService::bind_with_all_backends(
        &path,
        Duration::from_secs(30),
        Arc::new(FixedInspector),
        Arc::new(FixedCapturer),
        keyboard.executor(),
    )
    .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let mut client = ControllerClient::connect(&path, ClientId::new("keyboard-stop").unwrap())
        .await
        .unwrap();
    let ServerMessage::Observed { observation, .. } = client
        .request(&ClientMessage::Observe {
            request_id: RequestId::new(2),
            request: ObserveRequest {
                source: SourceSelector::Output {
                    output_id: OutputId("DP-1".into()),
                },
                continue_from: None,
                include_accessibility: false,
                accessibility_window: None,
                desktop: Some(DesktopSelector::Live {}),
            },
        })
        .await
        .unwrap()
    else {
        panic!("test observation failed")
    };
    let acted = client
        .request(&ClientMessage::Act {
            request_id: RequestId::new(3),
            request: waldo_protocol::ActRequest {
                observation_id: observation.id,
                actions: vec![Action::Key {
                    key: "shift".into(),
                    state: waldo_protocol::InputState::Pressed,
                }],
                verification: Vec::new(),
            },
        })
        .await
        .unwrap();
    let ServerMessage::Acted { result, .. } = &acted else {
        panic!("the Act did not answer: {acted:?}")
    };
    assert_eq!(
        result.receipts[0].status,
        ReceiptStatus::Executed,
        "{acted:?}"
    );
    if disconnect {
        keyboard.disconnect();
    }

    let stopped = client
        .request(&ClientMessage::Stop {
            request_id: RequestId::new(4),
            request: StopRequest::default(),
        })
        .await
        .unwrap();
    let ServerMessage::Stopped { result, .. } = stopped else {
        panic!("Stop did not answer")
    };
    let sent = keyboard.recorded();
    drop(client);
    shutdown_tx.send(()).unwrap();
    task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(path.parent().unwrap());
    (result.cleanup_limitation, sent, shift)
}

#[tokio::test]
async fn stop_releases_a_key_an_act_held_and_reports_no_limitation() {
    use waldo_virtual_keyboard::scripted::SentInput;

    let (limitation, sent, shift) = stop_after_holding_shift(false).await;
    assert_eq!(limitation, None);
    let keys: Vec<_> = sent
        .iter()
        .filter(|input| matches!(input, SentInput::Key { .. }))
        .copied()
        .collect();
    assert_eq!(
        keys,
        vec![
            SentInput::Key {
                keycode: shift,
                pressed: true
            },
            SentInput::Key {
                keycode: shift,
                pressed: false
            },
        ]
    );
}

#[tokio::test]
async fn stop_reports_keys_whose_release_did_not_reach_the_compositor() {
    let (limitation, _, _) = stop_after_holding_shift(true).await;
    let limitation = limitation.expect("a release that could not be flushed is reported");
    assert!(
        limitation.contains("keys may still be held"),
        "{limitation}"
    );
}

#[tokio::test]
async fn stop_reports_cleanup_that_left_state_unrestored() {
    let path = test_socket();
    let service = ControllerService::bind_with_all_backends(
        &path,
        Duration::from_secs(30),
        Arc::new(FixedInspector),
        Arc::new(FixedCapturer),
        Arc::new(UnrestoredCleanupExecutor),
    )
    .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let mut client = ControllerClient::connect(&path, ClientId::new("cleanup-test").unwrap())
        .await
        .unwrap();
    let observed = client
        .request(&ClientMessage::Observe {
            request_id: RequestId::new(2),
            request: ObserveRequest {
                source: SourceSelector::Output {
                    output_id: OutputId("DP-1".into()),
                },
                continue_from: None,
                include_accessibility: false,
                accessibility_window: None,
                desktop: Some(DesktopSelector::Live {}),
            },
        })
        .await
        .unwrap();
    let ServerMessage::Observed { observation, .. } = observed else {
        panic!("test observation failed")
    };
    let acted = client
        .request(&ClientMessage::Act {
            request_id: RequestId::new(3),
            request: waldo_protocol::ActRequest {
                observation_id: observation.id,
                actions: Vec::new(),
                verification: Vec::new(),
            },
        })
        .await
        .unwrap();
    assert!(matches!(acted, ServerMessage::Acted { .. }));

    let stopped = client
        .request(&ClientMessage::Stop {
            request_id: RequestId::new(4),
            request: StopRequest::default(),
        })
        .await
        .unwrap();
    let ServerMessage::Stopped { result, .. } = stopped else {
        panic!("Stop did not answer")
    };
    assert_eq!(result.released_sessions.len(), 1);
    assert_eq!(
        result.cleanup_limitation.as_deref(),
        Some("clipboard restoration failed")
    );

    drop(client);
    shutdown_tx.send(()).unwrap();
    task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

/// Loses the clipboard at the first lease's end, and at no later one.
#[derive(Default)]
struct FirstCleanupFails(AtomicBool);

impl ActionExecutor for FirstCleanupFails {
    fn execute(
        &self,
        _action: &Action,
        _cancellation: &ExecutionToken,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        Ok(ActionRoute::NiriIpc.into())
    }

    fn release_all(&self) -> Option<String> {
        (!self.0.swap(true, Ordering::SeqCst)).then(|| "clipboard restoration failed".into())
    }
}

const LAPSE_REPORT: &str = "an earlier driving lease on this desktop lapsed or lost its connection, and its clean-up left something unrestored: clipboard restoration failed";

/// Observes the live output and sends `actions` against that observation.
async fn observe_and_act(client: &mut ControllerClient, actions: Vec<Action>) -> ServerMessage {
    let observation_id = observe_live_output(client, 20).await;
    client
        .request(&ClientMessage::Act {
            request_id: RequestId::new(21),
            request: waldo_protocol::ActRequest {
                observation_id,
                actions,
                verification: Vec::new(),
            },
        })
        .await
        .unwrap()
}

fn previous_lease_limitation(acted: ServerMessage) -> Option<String> {
    let ServerMessage::Acted { result, .. } = acted else {
        panic!("Act did not return a result: {acted:?}")
    };
    assert_eq!(result.stop_reason, StopReason::Completed);
    assert_eq!(result.completion_error, None);
    result.previous_lease_limitation
}

#[tokio::test]
async fn the_next_driver_is_told_once_what_an_expired_lease_left() {
    let path = test_socket();
    let service = ControllerService::bind_with_all_backends(
        &path,
        Duration::ZERO,
        Arc::new(FixedInspector),
        Arc::new(FixedCapturer),
        Arc::new(FirstCleanupFails::default()),
    )
    .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let mut client = ControllerClient::connect(&path, ClientId::new("lapse-test").unwrap())
        .await
        .unwrap();

    // With no idle time allowed, each request ends the lease before it.
    let mut told = Vec::new();
    for _ in 0..3 {
        told.push(previous_lease_limitation(
            observe_and_act(&mut client, Vec::new()).await,
        ));
    }
    assert_eq!(told, [None, Some(LAPSE_REPORT.to_owned()), None]);

    drop(client);
    shutdown_tx.send(()).unwrap();
    task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

/// Waits for the live desktop's lease to end with its driver's connection.
async fn until_undriven(client: &mut ControllerClient) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let queried = client
                .request(&ClientMessage::Query {
                    request_id: RequestId::new(10),
                    request: QueryRequest {
                        include_windows: false,
                        desktop: Some(DesktopSelector::Live {}),
                    },
                })
                .await
                .unwrap();
            let ServerMessage::Queried { result, .. } = queried else {
                panic!("controller did not return lease state: {queried:?}")
            };
            if result.driving_session.is_none() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the first driver's lease did not end with its connection");
}

#[tokio::test]
async fn a_refused_act_leaves_a_disconnected_drivers_report_for_the_next() {
    let path = test_socket();
    let service = ControllerService::bind_with_all_backends(
        &path,
        Duration::from_secs(30),
        Arc::new(FixedInspector),
        Arc::new(FixedCapturer),
        Arc::new(FirstCleanupFails::default()),
    )
    .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let mut first = ControllerClient::connect(&path, ClientId::new("first-driver").unwrap())
        .await
        .unwrap();
    assert_eq!(
        previous_lease_limitation(observe_and_act(&mut first, Vec::new()).await),
        None
    );
    let mut second = ControllerClient::connect(&path, ClientId::new("second-driver").unwrap())
        .await
        .unwrap();
    drop(first);
    until_undriven(&mut second).await;

    // A position off the observed output is refused before anything runs.
    let refused = observe_and_act(
        &mut second,
        vec![Action::PointerMoveAbsolute {
            position: LogicalPoint {
                x: -500.0,
                y: -500.0,
            },
        }],
    )
    .await;
    assert!(
        matches!(refused, ServerMessage::Error { .. }),
        "{refused:?}"
    );
    assert_eq!(
        previous_lease_limitation(observe_and_act(&mut second, Vec::new()).await).as_deref(),
        Some(LAPSE_REPORT)
    );
    assert_eq!(
        previous_lease_limitation(observe_and_act(&mut second, Vec::new()).await),
        None
    );

    drop(second);
    shutdown_tx.send(()).unwrap();
    task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

/// Loses the clipboard at the first lease's end, and acts until cancelled.
struct ActsUntilCancelled {
    started: mpsc::Sender<()>,
    failed: FirstCleanupFails,
}

impl ActionExecutor for ActsUntilCancelled {
    fn execute(
        &self,
        action: &Action,
        cancellation: &ExecutionToken,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        self.started.send(()).unwrap();
        while !cancellation.is_cancelled() {
            std::thread::sleep(Duration::from_millis(2));
        }
        self.failed.execute(action, cancellation)
    }

    fn release_all(&self) -> Option<String> {
        self.failed.release_all()
    }
}

#[tokio::test]
async fn a_report_whose_act_was_answered_to_nobody_waits_for_the_next_driver() {
    let path = test_socket();
    let (started_tx, started_rx) = mpsc::channel();
    let service = ControllerService::bind_with_all_backends(
        &path,
        Duration::from_secs(30),
        Arc::new(FixedInspector),
        Arc::new(FixedCapturer),
        Arc::new(ActsUntilCancelled {
            started: started_tx,
            failed: FirstCleanupFails::default(),
        }),
    )
    .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let connect = |name: &str| ControllerClient::connect(&path, ClientId::new(name).unwrap());
    let mut first = connect("first-driver").await.unwrap();
    let mut second = connect("second-driver").await.unwrap();
    let mut third = connect("third-driver").await.unwrap();
    observe_and_act(&mut first, Vec::new()).await;
    drop(first);
    until_undriven(&mut third).await;

    // Its batch takes the first driver's report, and it goes before it is
    // answered.
    let acting = tokio::spawn(async move {
        let chord = Action::KeyChord {
            keys: vec!["Return".into()],
        };
        observe_and_act(&mut second, vec![chord]).await
    });
    tokio::task::spawn_blocking(move || started_rx.recv_timeout(Duration::from_secs(30)))
        .await
        .unwrap()
        .unwrap();
    acting.abort();
    assert!(acting.await.unwrap_err().is_cancelled());
    until_undriven(&mut third).await;
    assert_eq!(
        previous_lease_limitation(observe_and_act(&mut third, Vec::new()).await).as_deref(),
        Some(LAPSE_REPORT)
    );

    drop(third);
    shutdown_tx.send(()).unwrap();
    task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

/// Loses the clipboard at the first lease's end, once it may finish.
struct SlowCleanupFails {
    begun: mpsc::Sender<()>,
    finish: Mutex<mpsc::Receiver<()>>,
    failed: FirstCleanupFails,
}

impl ActionExecutor for SlowCleanupFails {
    fn execute(
        &self,
        action: &Action,
        cancellation: &ExecutionToken,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        self.failed.execute(action, cancellation)
    }

    fn release_all(&self) -> Option<String> {
        let limitation = self.failed.release_all();
        if limitation.is_some() {
            self.begun.send(()).unwrap();
            self.finish
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(30))
                .unwrap();
        }
        limitation
    }
}

// The clean-up holds the thread it runs on.
#[tokio::test(flavor = "multi_thread")]
async fn what_a_stop_left_is_told_to_the_next_driver_where_its_client_has_gone() {
    let path = test_socket();
    let (begun_tx, begun_rx) = mpsc::channel();
    let (finish_tx, finish_rx) = mpsc::channel();
    let service = ControllerService::bind_with_all_backends(
        &path,
        Duration::from_secs(30),
        Arc::new(FixedInspector),
        Arc::new(FixedCapturer),
        Arc::new(SlowCleanupFails {
            begun: begun_tx,
            finish: Mutex::new(finish_rx),
            failed: FirstCleanupFails::default(),
        }),
    )
    .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let mut first = ControllerClient::connect(&path, ClientId::new("first-driver").unwrap())
        .await
        .unwrap();
    let mut second = ControllerClient::connect(&path, ClientId::new("second-driver").unwrap())
        .await
        .unwrap();
    assert_eq!(
        previous_lease_limitation(observe_and_act(&mut first, Vec::new()).await),
        None
    );

    let stopping = tokio::spawn(async move {
        first
            .request(&ClientMessage::Stop {
                request_id: RequestId::new(30),
                request: StopRequest::default(),
            })
            .await
    });
    tokio::task::spawn_blocking(move || begun_rx.recv_timeout(Duration::from_secs(30)))
        .await
        .unwrap()
        .unwrap();
    stopping.abort();
    assert!(stopping.await.unwrap_err().is_cancelled());
    finish_tx.send(()).unwrap();

    // Its Act is refused while the Stop still ends the first lease.
    let told = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let acted = observe_and_act(&mut second, Vec::new()).await;
            if matches!(acted, ServerMessage::Acted { .. }) {
                break previous_lease_limitation(acted);
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(told.as_deref(), Some(LAPSE_REPORT));

    drop(second);
    shutdown_tx.send(()).unwrap();
    task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn stop_from_a_connection_that_drives_nothing_reaches_no_backend() {
    let path = test_socket();
    let releases = Arc::new(AtomicUsize::new(0));
    let service = ControllerService::bind_with_all_backends(
        &path,
        Duration::from_secs(30),
        Arc::new(FixedInspector),
        Arc::new(FixedCapturer),
        Arc::new(ReleaseTrackingExecutor {
            releases: Arc::clone(&releases),
        }),
    )
    .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let live = Some(waldo_protocol::DesktopSelector::Live {});
    let mut driver = ControllerClient::connect(&path, ClientId::new("stop-driver").unwrap())
        .await
        .unwrap();
    let mut reader = ControllerClient::connect(&path, ClientId::new("stop-reader").unwrap())
        .await
        .unwrap();
    let observed = driver
        .request(&ClientMessage::Observe {
            request_id: RequestId::new(2),
            request: ObserveRequest {
                source: SourceSelector::Output {
                    output_id: OutputId("DP-1".into()),
                },
                continue_from: None,
                include_accessibility: false,
                accessibility_window: None,
                desktop: live,
            },
        })
        .await
        .unwrap();
    let ServerMessage::Observed { observation, .. } = observed else {
        panic!("test observation failed")
    };
    let acted = driver
        .request(&ClientMessage::Act {
            request_id: RequestId::new(3),
            request: waldo_protocol::ActRequest {
                observation_id: observation.id,
                actions: Vec::new(),
                verification: Vec::new(),
            },
        })
        .await
        .unwrap();
    assert!(matches!(acted, ServerMessage::Acted { .. }));

    // The reader holds no lease, so its Stop has no cleanup authority: it
    // succeeds having released nothing, and the driver's held input and
    // lease are as they were.
    let stopped = reader
        .request(&ClientMessage::Stop {
            request_id: RequestId::new(2),
            request: StopRequest::default(),
        })
        .await
        .unwrap();
    let ServerMessage::Stopped { result, .. } = stopped else {
        panic!("a Stop outside a driving session did not answer: {stopped:?}")
    };
    assert_eq!(result.cleanup_limitation, None);
    assert_eq!(releases.load(Ordering::SeqCst), 0);
    let queried = reader
        .request(&ClientMessage::Query {
            request_id: RequestId::new(3),
            request: QueryRequest {
                include_windows: false,
                desktop: live,
            },
        })
        .await
        .unwrap();
    let ServerMessage::Queried { result, .. } = queried else {
        panic!("controller did not return lease state")
    };
    assert_eq!(result.driving_connection, Some(driver.connection_id()));

    // The driver's own Stop is granted the cleanup and releases once.
    let stopped = driver
        .request(&ClientMessage::Stop {
            request_id: RequestId::new(4),
            request: StopRequest::default(),
        })
        .await
        .unwrap();
    assert!(matches!(stopped, ServerMessage::Stopped { .. }));
    assert_eq!(releases.load(Ordering::SeqCst), 1);

    drop(driver);
    drop(reader);
    shutdown_tx.send(()).unwrap();
    task.await.unwrap().unwrap();
    assert_eq!(
        releases.load(Ordering::SeqCst),
        1,
        "shutdown with no lease left restores no backend"
    );
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn act_returns_mechanical_post_action_verification_results() {
    let path = test_socket();
    let service = ControllerService::bind_with_all_backends(
        &path,
        Duration::from_secs(30),
        Arc::new(FixedInspector),
        Arc::new(FixedCapturer),
        Arc::new(SuccessfulExecutor),
    )
    .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let mut client = ControllerClient::connect(&path, ClientId::new("verification-test").unwrap())
        .await
        .unwrap();
    let observed = client
        .request(&ClientMessage::Observe {
            request_id: RequestId::new(2),
            request: ObserveRequest {
                source: SourceSelector::Output {
                    output_id: OutputId("DP-1".into()),
                },
                continue_from: None,
                include_accessibility: false,
                accessibility_window: None,
                desktop: Some(DesktopSelector::Live {}),
            },
        })
        .await
        .unwrap();
    let ServerMessage::Observed { observation, .. } = observed else {
        panic!("test observation failed")
    };

    let acted = client
        .request(&ClientMessage::Act {
            request_id: RequestId::new(3),
            request: waldo_protocol::ActRequest {
                observation_id: observation.id,
                actions: Vec::new(),
                verification: vec![Predicate::FocusedWindow {
                    window_id: WindowId("41".into()),
                }],
            },
        })
        .await
        .unwrap();
    let ServerMessage::Acted { result, .. } = acted else {
        panic!("verified action did not return an Act result")
    };
    assert_eq!(result.stop_reason, StopReason::Completed);
    assert_eq!(result.verification, vec![true]);
    assert_eq!(result.application_outcome, ApplicationOutcome::Completed);
    assert_eq!(
        result.completion_evidence.verification_agreement,
        EvidenceAgreement::Agreed
    );

    drop(client);
    shutdown_tx.send(()).unwrap();
    task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn act_refuses_invalid_actions_and_unmeasurable_verification_before_dispatch() {
    let path = test_socket();
    let dispatches = Arc::new(AtomicUsize::new(0));
    let service = ControllerService::bind_with_all_backends(
        &path,
        Duration::from_secs(30),
        Arc::new(FixedInspector),
        Arc::new(FixedCapturer),
        Arc::new(SideEffectTrackingExecutor {
            dispatches: Arc::clone(&dispatches),
            releases: Arc::new(AtomicUsize::new(0)),
        }),
    )
    .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let mut client = ControllerClient::connect(&path, ClientId::new("unmeasurable-test").unwrap())
        .await
        .unwrap();
    let observed = client
        .request(&ClientMessage::Observe {
            request_id: RequestId::new(2),
            request: ObserveRequest {
                source: SourceSelector::Output {
                    output_id: OutputId("DP-1".into()),
                },
                continue_from: None,
                include_accessibility: false,
                accessibility_window: None,
                desktop: Some(DesktopSelector::Live {}),
            },
        })
        .await
        .unwrap();
    let ServerMessage::Observed { observation, .. } = observed else {
        panic!("test observation failed")
    };
    let window = Action::Window {
        window_id: WindowId("41".into()),
        operation: waldo_protocol::WindowOperation::Focus {},
    };
    let region = SourceSelector::Region {
        output_id: OutputId("DP-1".into()),
        region: LogicalRect {
            origin: LogicalPoint { x: 0.0, y: 0.0 },
            width: 100.0,
            height: 100.0,
        },
    };
    let cases = [
        // The batch's last capture makes the resulting observation a region,
        // so a frame comparison against the whole output measures nothing.
        (
            vec![window.clone(), Action::Capture { source: region }],
            Predicate::FrameChanged {
                from: observation.id,
            },
        ),
        // The observation was made without accessibility, so the resulting
        // one carries no semantic evidence.
        (
            vec![window.clone()],
            Predicate::ElementExists {
                element: waldo_protocol::ElementHandle("element-1".into()),
            },
        ),
        (vec![window.clone()], Predicate::ProcessExited { pid: 0 }),
    ];
    for (index, (actions, predicate)) in cases.into_iter().enumerate() {
        let acted = client
            .request(&ClientMessage::Act {
                request_id: RequestId::new(3 + index as u64),
                request: waldo_protocol::ActRequest {
                    observation_id: observation.id,
                    actions,
                    verification: vec![predicate.clone()],
                },
            })
            .await
            .unwrap();
        let ServerMessage::Error { error, .. } = acted else {
            panic!("{predicate:?} must be refused before the batch runs: {acted:?}")
        };
        assert_eq!(error.code, ErrorCode::InvalidRequest, "{predicate:?}");
    }
    let position = LogicalPoint { x: 20.0, y: 30.0 };
    let invalid_actions = [
        Action::PointerClick {
            position,
            button: waldo_protocol::PointerButton::Primary,
            count: 0,
        },
        Action::PointerDrag {
            from: position,
            to: position,
            button: waldo_protocol::PointerButton::Primary,
            duration_ms: 60_001,
        },
        Action::PointerPath {
            points: Vec::new(),
            duration_ms: 0,
        },
        Action::PointerPath {
            points: vec![position],
            duration_ms: 60_001,
        },
        Action::KeyChord { keys: Vec::new() },
        Action::Accessibility {
            element: waldo_protocol::ElementHandle("element-1".into()),
            operation: waldo_protocol::AccessibilityOperation::SetValue {
                value: "1e400".into(),
            },
        },
        Action::Accessibility {
            element: waldo_protocol::ElementHandle("element-1".into()),
            operation: waldo_protocol::AccessibilityOperation::SetValue {
                value: "NaN".into(),
            },
        },
        Action::Accessibility {
            element: waldo_protocol::ElementHandle("element-1".into()),
            operation: waldo_protocol::AccessibilityOperation::SetValue {
                value: "none".into(),
            },
        },
        Action::Window {
            window_id: WindowId("41".into()),
            operation: waldo_protocol::WindowOperation::SetSize {
                width: 0,
                height: 10,
            },
        },
        Action::ClipboardWrite {
            mime_type: "text/plain".into(),
            data_base64: "!".into(),
        },
        Action::ClipboardRead {
            mime_type: String::new(),
        },
        Action::ClipboardWriteOffer {
            representations: Vec::new(),
        },
        Action::Wait {
            predicate: Predicate::ProcessExited { pid: 0 },
            timeout_ms: 0,
        },
        Action::Wait {
            predicate: Predicate::ProcessExited { pid: 1 },
            timeout_ms: 60_001,
        },
        Action::Capture {
            source: SourceSelector::Region {
                output_id: OutputId("DP-1".into()),
                region: LogicalRect {
                    origin: position,
                    width: 0.0,
                    height: 1.0,
                },
            },
        },
    ];
    for (index, invalid) in invalid_actions.into_iter().enumerate() {
        let response = client
            .request(&ClientMessage::Act {
                request_id: RequestId::new(10 + index as u64),
                request: waldo_protocol::ActRequest {
                    observation_id: observation.id,
                    actions: vec![window.clone(), invalid.clone()],
                    verification: Vec::new(),
                },
            })
            .await
            .unwrap();
        let ServerMessage::Error { error, .. } = response else {
            panic!("{invalid:?} must be refused before the batch runs: {response:?}");
        };
        assert_eq!(error.code, ErrorCode::InvalidRequest, "{invalid:?}");
    }
    let response = client
        .request(&ClientMessage::Act {
            request_id: RequestId::new(30),
            request: waldo_protocol::ActRequest {
                observation_id: observation.id,
                actions: vec![
                    window,
                    Action::Text {
                        // The text fits alone, but the complete clipboard offer exceeds 16 MiB.
                        text: "x".repeat(4 * 1024 * 1024),
                        route: waldo_protocol::TextRoutePreference::ClipboardPaste,
                    },
                ],
                verification: Vec::new(),
            },
        })
        .await
        .unwrap();
    let ServerMessage::Error { error, .. } = response else {
        panic!("oversized paste must be refused before the batch runs: {response:?}");
    };
    assert_eq!(error.code, ErrorCode::UnsupportedCapability);
    assert!(error.message.contains("transfer limit"));
    assert_eq!(dispatches.load(Ordering::SeqCst), 0);

    drop(client);
    shutdown_tx.send(()).unwrap();
    task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn element_verification_on_a_desktop_without_accessibility_is_refused_before_any_action() {
    let path = test_socket();
    let dispatches = Arc::new(AtomicUsize::new(0));
    let service = ControllerService::bind_with_all_backends(
        &path,
        Duration::from_secs(30),
        Arc::new(FixedInspector),
        Arc::new(FixedCapturer),
        Arc::new(SideEffectTrackingExecutor {
            dispatches: Arc::clone(&dispatches),
            releases: Arc::new(AtomicUsize::new(0)),
        }),
    )
    .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let mut client =
        ControllerClient::connect(&path, ClientId::new("no-accessibility-test").unwrap())
            .await
            .unwrap();
    let observed = client
        .request(&ClientMessage::Observe {
            request_id: RequestId::new(2),
            request: ObserveRequest {
                source: SourceSelector::Output {
                    output_id: OutputId("DP-1".into()),
                },
                continue_from: None,
                include_accessibility: true,
                accessibility_window: None,
                desktop: Some(DesktopSelector::Live {}),
            },
        })
        .await
        .unwrap();
    let ServerMessage::Observed { observation, .. } = observed else {
        panic!("test observation failed")
    };
    assert!(!observation.accessibility_available);
    assert!(
        observation.accessibility_limitation.is_some(),
        "requested semantics that cannot be given must say why"
    );

    let acted = client
        .request(&ClientMessage::Act {
            request_id: RequestId::new(3),
            request: waldo_protocol::ActRequest {
                observation_id: observation.id,
                actions: vec![Action::Window {
                    window_id: WindowId("41".into()),
                    operation: waldo_protocol::WindowOperation::Focus {},
                }],
                verification: vec![Predicate::ElementExists {
                    element: waldo_protocol::ElementHandle("element-1".into()),
                }],
            },
        })
        .await
        .unwrap();
    let ServerMessage::Error { error, .. } = acted else {
        panic!("element verification must be refused before the batch runs: {acted:?}")
    };
    assert_eq!(error.code, ErrorCode::UnsupportedCapability);
    assert_eq!(dispatches.load(Ordering::SeqCst), 0);

    let waited = client
        .request(&ClientMessage::Act {
            request_id: RequestId::new(4),
            request: waldo_protocol::ActRequest {
                observation_id: observation.id,
                actions: vec![
                    Action::Window {
                        window_id: WindowId("41".into()),
                        operation: waldo_protocol::WindowOperation::Focus {},
                    },
                    Action::Wait {
                        predicate: Predicate::ElementState {
                            element: waldo_protocol::ElementHandle("element-1".into()),
                            state: "focused".into(),
                            present: true,
                        },
                        timeout_ms: 500,
                    },
                ],
                verification: Vec::new(),
            },
        })
        .await
        .unwrap();
    let ServerMessage::Error { error, .. } = waited else {
        panic!("an element wait must be refused before the batch runs: {waited:?}")
    };
    assert_eq!(error.code, ErrorCode::UnsupportedCapability);
    assert!(error.message.contains("element wait"), "{}", error.message);
    assert_eq!(dispatches.load(Ordering::SeqCst), 0);

    drop(client);
    shutdown_tx.send(()).unwrap();
    task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn a_pointer_path_waits_for_and_verifies_its_resulting_frame() {
    let path = test_socket();
    let service = ControllerService::bind_with_all_backends(
        &path,
        Duration::from_secs(30),
        Arc::new(FixedInspector),
        Arc::new(SettlingFrameCapturer {
            calls: AtomicUsize::new(0),
        }),
        Arc::new(RecordingPointerExecutor {
            actions: Arc::new(Mutex::new(Vec::new())),
        }),
    )
    .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let mut client =
        ControllerClient::connect(&path, ClientId::new("pointer-path-frame-test").unwrap())
            .await
            .unwrap();
    let observed = client
        .request(&ClientMessage::Observe {
            request_id: RequestId::new(2),
            request: ObserveRequest {
                source: SourceSelector::Output {
                    output_id: OutputId("DP-1".into()),
                },
                continue_from: None,
                include_accessibility: false,
                accessibility_window: None,
                desktop: Some(DesktopSelector::Live {}),
            },
        })
        .await
        .unwrap();
    let ServerMessage::Observed { observation, .. } = observed else {
        panic!("test observation failed")
    };
    let before = observation.image.data_base64;

    let acted = client
        .request(&ClientMessage::Act {
            request_id: RequestId::new(3),
            request: waldo_protocol::ActRequest {
                observation_id: observation.id,
                actions: vec![Action::PointerPath {
                    points: vec![
                        LogicalPoint { x: 10.0, y: 10.0 },
                        LogicalPoint { x: 40.0, y: 30.0 },
                    ],
                    duration_ms: 0,
                }],
                verification: vec![Predicate::FrameChanged {
                    from: observation.id,
                }],
            },
        })
        .await
        .unwrap();
    let ServerMessage::Acted { result, .. } = acted else {
        panic!("action did not return a result")
    };
    assert_eq!(result.verification, vec![true], "{result:?}");
    let settled = result.observation.unwrap();
    assert_eq!(
        result.completion_evidence.frame_state,
        ApplicationFrameState::Settled
    );
    assert!(!result.completion_evidence.settle_deadline_reached);
    assert_ne!(settled.image.data_base64, before);
    assert!(settled.captured_at_unix_ms >= 4);

    drop(client);
    shutdown_tx.send(()).unwrap();
    task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn act_waits_past_transient_changes_for_a_quiet_post_action_frame() {
    let path = test_socket();
    let service = ControllerService::bind_with_all_backends(
        &path,
        Duration::from_secs(30),
        Arc::new(FixedInspector),
        Arc::new(SettlingFrameCapturer {
            calls: AtomicUsize::new(0),
        }),
        Arc::new(SuccessfulExecutor),
    )
    .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let mut client = ControllerClient::connect(&path, ClientId::new("fresh-frame-test").unwrap())
        .await
        .unwrap();
    let observed = client
        .request(&ClientMessage::Observe {
            request_id: RequestId::new(2),
            request: ObserveRequest {
                source: SourceSelector::Output {
                    output_id: OutputId("DP-1".into()),
                },
                continue_from: None,
                include_accessibility: false,
                accessibility_window: None,
                desktop: Some(DesktopSelector::Live {}),
            },
        })
        .await
        .unwrap();
    let ServerMessage::Observed { observation, .. } = observed else {
        panic!("test observation failed")
    };
    let before = observation.image.data_base64;

    let acted = client
        .request(&ClientMessage::Act {
            request_id: RequestId::new(3),
            request: waldo_protocol::ActRequest {
                observation_id: observation.id,
                actions: vec![Action::Text {
                    text: "changed".into(),
                    route: waldo_protocol::TextRoutePreference::VirtualKeyboard,
                }],
                verification: Vec::new(),
            },
        })
        .await
        .unwrap();
    let ServerMessage::Acted { result, .. } = acted else {
        panic!("action did not return a result")
    };
    let settled = result.observation.unwrap();
    assert_eq!(result.application_outcome, ApplicationOutcome::Inconclusive);
    assert_eq!(
        result.completion_evidence.frame_state,
        ApplicationFrameState::Settled
    );
    assert!(!result.completion_evidence.settle_deadline_reached);
    assert_ne!(settled.image.data_base64, before);
    assert!(settled.captured_at_unix_ms >= 4);

    drop(client);
    shutdown_tx.send(()).unwrap();
    task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn cursor_only_damage_cannot_satisfy_application_frame_change() {
    let path = test_socket();
    let service = ControllerService::bind_with_all_backends(
        &path,
        Duration::from_secs(30),
        Arc::new(FixedInspector),
        Arc::new(CursorOnlyCapturer {
            composite_calls: AtomicUsize::new(0),
        }),
        Arc::new(SuccessfulExecutor),
    )
    .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let mut client = ControllerClient::connect(&path, ClientId::new("cursor-only-test").unwrap())
        .await
        .unwrap();
    let observed = client
        .request(&ClientMessage::Observe {
            request_id: RequestId::new(2),
            request: ObserveRequest {
                source: SourceSelector::Output {
                    output_id: OutputId("DP-1".into()),
                },
                continue_from: None,
                include_accessibility: false,
                accessibility_window: None,
                desktop: Some(DesktopSelector::Live {}),
            },
        })
        .await
        .unwrap();
    let ServerMessage::Observed { observation, .. } = observed else {
        panic!("test observation failed")
    };
    let acted = client
        .request(&ClientMessage::Act {
            request_id: RequestId::new(3),
            request: waldo_protocol::ActRequest {
                observation_id: observation.id,
                actions: vec![
                    Action::PointerClick {
                        position: LogicalPoint { x: 20.0, y: 20.0 },
                        button: waldo_protocol::PointerButton::Primary,
                        count: 1,
                    },
                    Action::Wait {
                        predicate: Predicate::FrameChanged {
                            from: observation.id,
                        },
                        timeout_ms: 50,
                    },
                ],
                verification: Vec::new(),
            },
        })
        .await
        .unwrap();
    let ServerMessage::Acted { result, .. } = acted else {
        panic!("cursor-only batch did not return an Act result")
    };
    assert_eq!(
        result.receipts[0].status,
        waldo_protocol::ReceiptStatus::Executed
    );
    assert_eq!(
        result.receipts[1].status,
        waldo_protocol::ReceiptStatus::Failed
    );
    assert_eq!(result.stop_reason, StopReason::WaitFailed);
    assert_eq!(result.application_outcome, ApplicationOutcome::Inconclusive);
    assert_eq!(
        result.completion_evidence.frame_state,
        ApplicationFrameState::CursorOnly
    );

    drop(client);
    shutdown_tx.send(()).unwrap();
    task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn application_frame_change_satisfies_wait_at_the_final_consumer() {
    let path = test_socket();
    let capturer = Arc::new(ApplicationChangeCapturer {
        application_calls: AtomicUsize::new(0),
    });
    let service = ControllerService::bind_with_all_backends(
        &path,
        Duration::from_secs(30),
        Arc::new(FixedInspector),
        capturer.clone(),
        Arc::new(SuccessfulExecutor),
    )
    .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let mut client =
        ControllerClient::connect(&path, ClientId::new("application-change-test").unwrap())
            .await
            .unwrap();
    let observed = client
        .request(&ClientMessage::Observe {
            request_id: RequestId::new(2),
            request: ObserveRequest {
                source: SourceSelector::Output {
                    output_id: OutputId("DP-1".into()),
                },
                continue_from: None,
                include_accessibility: false,
                accessibility_window: None,
                desktop: Some(DesktopSelector::Live {}),
            },
        })
        .await
        .unwrap();
    let ServerMessage::Observed { observation, .. } = observed else {
        panic!("test observation failed")
    };
    let acted = client
        .request(&ClientMessage::Act {
            request_id: RequestId::new(3),
            request: waldo_protocol::ActRequest {
                observation_id: observation.id,
                actions: vec![
                    Action::PointerClick {
                        position: LogicalPoint { x: 20.0, y: 20.0 },
                        button: waldo_protocol::PointerButton::Primary,
                        count: 1,
                    },
                    Action::Wait {
                        predicate: Predicate::FrameChanged {
                            from: observation.id,
                        },
                        timeout_ms: 50,
                    },
                ],
                verification: Vec::new(),
            },
        })
        .await
        .unwrap();
    let ServerMessage::Acted { result, .. } = acted else {
        panic!("application-change batch did not return an Act result")
    };
    assert_eq!(result.stop_reason, StopReason::Completed);
    assert_eq!(result.application_outcome, ApplicationOutcome::Completed);
    // Observe and the successful wait each consumed one application frame.
    let sampled_frames = capturer.application_calls.load(Ordering::SeqCst) - 2;
    assert!(sampled_frames >= 2, "settling needs more than one sample");
    assert_eq!(
        result.completion_evidence.frames_compared,
        Some(u32::try_from(sampled_frames).unwrap())
    );
    assert_eq!(
        result.receipts[0].status,
        waldo_protocol::ReceiptStatus::Executed
    );
    assert_eq!(
        result.receipts[1].status,
        waldo_protocol::ReceiptStatus::Executed
    );
    assert_eq!(result.receipts[1].predicate_result, Some(true));
    assert_eq!(
        result.completion_evidence.frame_state,
        ApplicationFrameState::Settled
    );
    assert!(!result.completion_evidence.settle_deadline_reached);

    drop(client);
    shutdown_tx.send(()).unwrap();
    task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn continuous_repaint_is_changing_at_an_explicit_settle_deadline() {
    let path = test_socket();
    let service = ControllerService::bind_with_all_backends(
        &path,
        Duration::from_secs(30),
        Arc::new(FixedInspector),
        Arc::new(ContinuousApplicationCapturer {
            calls: AtomicUsize::new(0),
        }),
        Arc::new(SuccessfulExecutor),
    )
    .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let mut client =
        ControllerClient::connect(&path, ClientId::new("continuous-frame-test").unwrap())
            .await
            .unwrap();
    let output_id = OutputId("DP-1".into());
    for source in [
        SourceSelector::Output {
            output_id: output_id.clone(),
        },
        SourceSelector::Region {
            output_id,
            region: LogicalRect {
                origin: LogicalPoint { x: 10.0, y: 20.0 },
                width: 100.0,
                height: 80.0,
            },
        },
    ] {
        let observed = client
            .request(&ClientMessage::Observe {
                request_id: RequestId::new(2),
                request: ObserveRequest {
                    source: SourceSelector::Output {
                        output_id: OutputId("DP-1".into()),
                    },
                    continue_from: None,
                    include_accessibility: false,
                    accessibility_window: None,
                    desktop: Some(DesktopSelector::Live {}),
                },
            })
            .await
            .unwrap();
        let ServerMessage::Observed { observation, .. } = observed else {
            panic!("test observation failed")
        };
        let mut actions = vec![Action::Text {
            text: "dispatched".into(),
            route: waldo_protocol::TextRoutePreference::VirtualKeyboard,
        }];
        if source != observation.source {
            actions.push(Action::Capture {
                source: source.clone(),
            });
        }
        actions.push(Action::Wait {
            predicate: Predicate::FocusedWindow {
                window_id: WindowId("41".into()),
            },
            timeout_ms: 0,
        });
        let acted = client
            .request(&ClientMessage::Act {
                request_id: RequestId::new(3),
                request: waldo_protocol::ActRequest {
                    observation_id: observation.id,
                    actions,
                    verification: vec![Predicate::FocusedWindow {
                        window_id: WindowId("41".into()),
                    }],
                },
            })
            .await
            .unwrap();
        let ServerMessage::Acted { result, .. } = acted else {
            panic!("continuous repaint did not return an Act result")
        };
        assert_eq!(
            result.receipts[0].status,
            waldo_protocol::ReceiptStatus::Executed
        );
        let wait = result.receipts.last().unwrap();
        assert_eq!(wait.status, ReceiptStatus::Executed);
        assert_eq!(wait.predicate_result, Some(true));
        assert_eq!(result.application_outcome, ApplicationOutcome::Inconclusive);
        assert_eq!(
            result.completion_evidence.frame_state,
            ApplicationFrameState::Changing
        );
        assert!(result.completion_evidence.settle_deadline_reached);
        assert_eq!(
            result.completion_evidence.verification_agreement,
            EvidenceAgreement::Agreed
        );

        assert_eq!(result.verification, vec![true]);
        assert_eq!(result.observation.unwrap().source, source);
    }

    drop(client);
    shutdown_tx.send(()).unwrap();
    task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn contradictory_final_evidence_is_inconclusive_not_completed() {
    let path = test_socket();
    let service = ControllerService::bind_with_all_backends(
        &path,
        Duration::from_secs(30),
        Arc::new(FixedInspector),
        Arc::new(FixedCapturer),
        Arc::new(SuccessfulExecutor),
    )
    .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let mut client = ControllerClient::connect(&path, ClientId::new("contradiction-test").unwrap())
        .await
        .unwrap();
    let observed = client
        .request(&ClientMessage::Observe {
            request_id: RequestId::new(2),
            request: ObserveRequest {
                source: SourceSelector::Output {
                    output_id: OutputId("DP-1".into()),
                },
                continue_from: None,
                include_accessibility: false,
                accessibility_window: None,
                desktop: Some(DesktopSelector::Live {}),
            },
        })
        .await
        .unwrap();
    let ServerMessage::Observed { observation, .. } = observed else {
        panic!("test observation failed")
    };
    let acted = client
        .request(&ClientMessage::Act {
            request_id: RequestId::new(3),
            request: waldo_protocol::ActRequest {
                observation_id: observation.id,
                actions: Vec::new(),
                verification: vec![
                    Predicate::FocusedWindow {
                        window_id: WindowId("41".into()),
                    },
                    Predicate::FrameChanged {
                        from: observation.id,
                    },
                ],
            },
        })
        .await
        .unwrap();
    let ServerMessage::Acted { result, .. } = acted else {
        panic!("contradictory verification did not return an Act result")
    };
    assert_eq!(result.verification, vec![true, false]);
    assert_eq!(result.stop_reason, StopReason::Completed);
    assert_eq!(result.application_outcome, ApplicationOutcome::Inconclusive);
    assert_eq!(
        result.completion_evidence.verification_agreement,
        EvidenceAgreement::Contradictory
    );

    let failed = client
        .request(&ClientMessage::Act {
            request_id: RequestId::new(4),
            request: waldo_protocol::ActRequest {
                observation_id: observation.id,
                actions: Vec::new(),
                verification: vec![
                    Predicate::FocusedWindow {
                        window_id: WindowId("missing-window".into()),
                    },
                    Predicate::FrameChanged {
                        from: observation.id,
                    },
                ],
            },
        })
        .await
        .unwrap();
    let ServerMessage::Acted { result, .. } = failed else {
        panic!("failed verification did not return an Act result")
    };
    assert_eq!(result.verification, vec![false, false]);
    assert_eq!(result.stop_reason, StopReason::VerificationFailed);
    assert_eq!(result.application_outcome, ApplicationOutcome::Failed);
    assert_eq!(
        result.completion_evidence.verification_agreement,
        EvidenceAgreement::Agreed
    );

    drop(client);
    shutdown_tx.send(()).unwrap();
    task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn intercepted_rejected_and_blocked_input_remains_only_dispatched() {
    let path = test_socket();
    let service = ControllerService::bind_with_all_backends(
        &path,
        Duration::from_secs(30),
        Arc::new(FixedInspector),
        Arc::new(FixedCapturer),
        Arc::new(SuccessfulExecutor),
    )
    .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let mut client =
        ControllerClient::connect(&path, ClientId::new("rejected-input-test").unwrap())
            .await
            .unwrap();
    let observed = client
        .request(&ClientMessage::Observe {
            request_id: RequestId::new(2),
            request: ObserveRequest {
                source: SourceSelector::Output {
                    output_id: OutputId("DP-1".into()),
                },
                continue_from: None,
                include_accessibility: false,
                accessibility_window: None,
                desktop: Some(DesktopSelector::Live {}),
            },
        })
        .await
        .unwrap();
    let ServerMessage::Observed { observation, .. } = observed else {
        panic!("test observation failed")
    };
    let destination_before = observation.image.data_base64.clone();
    let acted = client
        .request(&ClientMessage::Act {
            request_id: RequestId::new(3),
            request: waldo_protocol::ActRequest {
                observation_id: observation.id,
                actions: vec![
                    Action::PointerClick {
                        position: LogicalPoint { x: 20.0, y: 20.0 },
                        button: waldo_protocol::PointerButton::Primary,
                        count: 1,
                    },
                    Action::Text {
                        text: "rejected".into(),
                        route: waldo_protocol::TextRoutePreference::ClipboardPaste,
                    },
                    Action::KeyChord {
                        keys: vec!["Control".into(), "v".into()],
                    },
                ],
                verification: Vec::new(),
            },
        })
        .await
        .unwrap();
    let ServerMessage::Acted { result, .. } = acted else {
        panic!("rejected input did not return an Act result")
    };
    assert!(
        result
            .receipts
            .iter()
            .all(|receipt| receipt.status == waldo_protocol::ReceiptStatus::Executed)
    );
    assert_eq!(result.stop_reason, StopReason::Completed);
    assert_eq!(result.application_outcome, ApplicationOutcome::Inconclusive);
    assert_eq!(
        result.completion_evidence.frame_state,
        ApplicationFrameState::Unchanged
    );
    assert!(result.completion_evidence.settle_deadline_reached);
    assert_eq!(
        result.observation.unwrap().image.data_base64,
        destination_before
    );

    drop(client);
    shutdown_tx.send(()).unwrap();
    task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn failed_grounding_validation_rolls_back_new_driving_authority() {
    let path = test_socket();
    let service = ControllerService::bind_with_all_backends(
        &path,
        Duration::from_secs(30),
        Arc::new(ChangedAfterObservationInspector {
            calls: AtomicUsize::new(0),
        }),
        Arc::new(FixedCapturer),
        Arc::new(SuccessfulExecutor),
    )
    .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let mut client = ControllerClient::connect(&path, ClientId::new("rollback-test").unwrap())
        .await
        .unwrap();
    let observed = client
        .request(&ClientMessage::Observe {
            request_id: RequestId::new(2),
            request: ObserveRequest {
                source: SourceSelector::Output {
                    output_id: OutputId("DP-1".into()),
                },
                continue_from: None,
                include_accessibility: false,
                accessibility_window: None,
                desktop: Some(DesktopSelector::Live {}),
            },
        })
        .await
        .unwrap();
    let ServerMessage::Observed { observation, .. } = observed else {
        panic!("test observation failed")
    };
    let rejected = client
        .request(&ClientMessage::Act {
            request_id: RequestId::new(3),
            request: waldo_protocol::ActRequest {
                observation_id: observation.id,
                actions: Vec::new(),
                verification: Vec::new(),
            },
        })
        .await
        .unwrap();
    assert!(matches!(
        rejected,
        ServerMessage::Error {
            error: ProtocolError {
                code: ErrorCode::GeometryChanged,
                ..
            },
            ..
        }
    ));

    let queried = client
        .request(&ClientMessage::Query {
            request_id: RequestId::new(4),
            request: QueryRequest {
                include_windows: false,
                desktop: Some(DesktopSelector::Live {}),
            },
        })
        .await
        .unwrap();
    let ServerMessage::Queried { result, .. } = queried else {
        panic!("controller did not return lease state")
    };
    assert_eq!(result.driving_session, None);

    drop(client);
    shutdown_tx.send(()).unwrap();
    task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn binding_refuses_a_symlinked_socket_directory() {
    let path = test_socket();
    let root = path.parent().unwrap();
    let real = root.join("real");
    let linked = root.join("linked");
    fs::create_dir_all(&real).unwrap();
    symlink(&real, &linked).unwrap();

    let error = ControllerService::bind(
        linked.join("controller.sock"),
        Duration::from_secs(30),
        &waldo_settings::Settings::from_sources(None, [], None).unwrap(),
    )
    .err()
    .expect("a symlinked socket directory must be refused");

    assert!(error.to_string().contains("not a real directory"));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn binding_never_replaces_an_unrelated_file() {
    let path = test_socket();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::set_permissions(path.parent().unwrap(), fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(&path, "operator data").unwrap();

    let error = ControllerService::bind(
        &path,
        Duration::from_secs(30),
        &waldo_settings::Settings::from_sources(None, [], None).unwrap(),
    )
    .err()
    .expect("an unrelated file at the socket path must be refused");

    assert!(
        error
            .to_string()
            .contains("is not a socket owned by this user")
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), "operator data");
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn binding_does_not_change_an_existing_shared_directory() {
    let path = test_socket();
    let parent = path.parent().unwrap();
    fs::create_dir_all(parent).unwrap();
    fs::set_permissions(parent, fs::Permissions::from_mode(0o755)).unwrap();

    let error = ControllerService::bind(
        &path,
        Duration::from_secs(30),
        &waldo_settings::Settings::from_sources(None, [], None).unwrap(),
    )
    .err()
    .expect("an existing shared directory must be refused");

    assert!(error.to_string().contains("accessible by another user"));
    assert_eq!(
        fs::metadata(parent).unwrap().permissions().mode() & 0o777,
        0o755
    );
    let _ = fs::remove_dir_all(parent);
}

/// An inspector whose Niri connection always fails.
struct FailingInspector;

impl SessionInspector for FailingInspector {
    fn inspect(&self, _include_windows: bool) -> Result<NiriSnapshot, waldo_niri::InspectionError> {
        Err(waldo_niri::InspectionError::NiriReply(
            "compositor socket refused".into(),
        ))
    }
}

#[tokio::test]
async fn connected_clients_learn_why_start_up_inspection_failed() {
    let path = test_socket();
    let service = ControllerService::bind_with_inspector(
        &path,
        Duration::from_secs(30),
        Arc::new(FailingInspector),
    )
    .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let mut stream = tokio::net::UnixStream::connect(&path).await.unwrap();
    write_message(
        &mut stream,
        &ClientMessage::Hello {
            request_id: RequestId::new(1),
            schema_major: SCHEMA_MAJOR_VERSION,
            client_id: ClientId::new("start-up-test").unwrap(),
        },
    )
    .await
    .unwrap();
    let ServerMessage::Connected { capabilities, .. } = read_message(&mut stream).await.unwrap()
    else {
        panic!("the controller did not accept the client")
    };
    let limitation = capabilities.niri_ipc.limitation.unwrap();
    assert!(
        limitation.starts_with("desktop inspection failed at start-up: "),
        "{limitation}"
    );
    assert!(
        limitation.contains("compositor socket refused"),
        "{limitation}"
    );

    drop(stream);
    shutdown_tx.send(()).unwrap();
    task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn binding_refuses_a_socket_another_controller_is_serving() {
    let path = test_socket();
    let serving = bind_test_service(&path);

    let error = ControllerService::bind_with_inspector(
        &path,
        Duration::from_secs(30),
        Arc::new(UnavailableInspector::new("test session")),
    )
    .err()
    .expect("a socket a running controller serves must be refused");

    assert!(
        error
            .to_string()
            .contains("another controller is already serving")
    );
    assert!(std::os::unix::net::UnixStream::connect(&path).is_ok());
    drop(serving);
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn binding_replaces_a_stale_socket_nobody_serves() {
    let path = test_socket();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::set_permissions(path.parent().unwrap(), fs::Permissions::from_mode(0o700)).unwrap();
    // Create the socket node without a listener that a concurrent fork could inherit.
    mknod(&path, SFlag::S_IFSOCK, Mode::S_IRUSR | Mode::S_IWUSR, 0).unwrap();

    let service = bind_test_service(&path);

    assert!(std::os::unix::net::UnixStream::connect(&path).is_ok());
    drop(service);
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn shutdown_does_not_remove_a_path_that_replaced_the_bound_socket() {
    let path = test_socket();
    let moved = path.with_extension("moved");
    let service = bind_test_service(&path);
    fs::rename(&path, &moved).unwrap();
    fs::write(&path, "replacement").unwrap();

    drop(service);

    assert_eq!(fs::read_to_string(&path).unwrap(), "replacement");
    let _ = fs::remove_dir_all(path.parent().unwrap());
}
