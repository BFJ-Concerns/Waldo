//! What an observation and an Act give of a window's elements, from the
//! controller's socket down to an application whose answers the test scripts.

use std::{
    fs,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use waldo_accessibility::{
    AccessibilityBackend,
    scripted::{Answer, Field, ScriptedBus},
};
use waldo_action::{ActionExecution, ActionExecutionFailure, ActionExecutor};
use waldo_controller::ExecutionToken;
use waldo_niri::{InspectionError, NiriSnapshot, SessionInspector};
use waldo_protocol::{
    ActRequest, Action, ActionRoute, ClientId, ClientMessage, DesktopSelector, LogicalPoint,
    LogicalRect, Observation, ObserveRequest, OutputId, OutputState, OutputTransform,
    ReceiptStatus, RequestId, ServerMessage, SourceSelector, StopReason, StopRequest, WindowState,
};
use waldo_screencopy::{Capture, CaptureError, ScreenCapturer};
use waldo_service::{ControllerService, DesktopBackends, NoPrivateDesktops};
use waldo_socket::PipelinedControllerClient;

/// One output showing these windows, the first of which has focus.
struct Windows(Vec<WindowState>);

impl SessionInspector for Windows {
    fn inspect(&self, _: bool) -> Result<NiriSnapshot, InspectionError> {
        let mut snapshot = NiriSnapshot::unavailable("test session");
        snapshot.outputs = vec![OutputState {
            id: OutputId("DP-1".into()),
            name: "DP-1".into(),
            logical_bounds: LogicalRect {
                origin: LogicalPoint { x: 0.0, y: 0.0 },
                width: 1920.0,
                height: 1080.0,
            },
            pixel_size: None,
            scale: 1.0,
            transform: OutputTransform::Normal,
            focused: true,
        }];
        snapshot.focused_window = Some(self.0[0].id.clone());
        snapshot.windows = self.0.clone();
        Ok(snapshot)
    }
}

struct StillFrame;

impl ScreenCapturer for StillFrame {
    fn available(&self) -> bool {
        true
    }

    fn capture_output(&self, _: &str) -> Result<Capture, CaptureError> {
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
        _: i32,
        _: i32,
        _: i32,
        _: i32,
    ) -> Result<Capture, CaptureError> {
        self.capture_output(output_name)
    }
}

struct Accepting;

impl ActionExecutor for Accepting {
    fn execute(
        &self,
        _: &Action,
        _: &ExecutionToken,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        Ok(ActionRoute::VirtualKeyboard.into())
    }
}

/// A controller of a live desktop of `windows`, whose application is on
/// `bus`, with a client connected to it.
struct Served {
    client: PipelinedControllerClient,
    shutdown: tokio::sync::oneshot::Sender<()>,
    service: tokio::task::JoinHandle<()>,
    directory: PathBuf,
}

impl Served {
    async fn start(name: &str, bus: &ScriptedBus, windows: Vec<WindowState>) -> Self {
        let directory =
            std::env::temp_dir().join(format!("waldo-elements-{name}-{}", std::process::id()));
        let socket = directory.join("controller.sock");
        let service = ControllerService::bind_with_desktops(
            &socket,
            Duration::from_secs(30),
            DesktopBackends {
                inspector: Arc::new(Windows(windows)),
                capturer: Arc::new(StillFrame),
                accessibility: Some(Arc::new(
                    AccessibilityBackend::initialise(&bus.endpoints()).unwrap(),
                )),
                accessibility_failure: None,
                executor: Arc::new(Accepting),
            },
            Arc::new(NoPrivateDesktops::new("this test has none")),
        )
        .unwrap();
        let (shutdown, stopped) = tokio::sync::oneshot::channel();
        let service = tokio::spawn(async {
            service
                .run_until(async {
                    let _ = stopped.await;
                })
                .await
                .unwrap();
        });
        let client = PipelinedControllerClient::connect(&socket, ClientId::new(name).unwrap())
            .await
            .unwrap();
        Self {
            client,
            shutdown,
            service,
            directory,
        }
    }

    async fn observe(&self) -> Observation {
        let reply = self
            .client
            .request(ClientMessage::Observe {
                request_id: RequestId::new(1),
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
        let ServerMessage::Observed { observation, .. } = reply else {
            panic!("Observe failed: {reply:?}");
        };
        observation
    }

    async fn end(self) {
        drop(self.client);
        self.shutdown.send(()).unwrap();
        self.service.await.unwrap();
        let _ = fs::remove_dir_all(self.directory);
    }
}

fn as_usual(_: &str, _: &mut Field) -> Answer {
    Answer::AsUsual
}

#[tokio::test(flavor = "multi_thread")]
async fn an_observation_gives_no_elements_that_may_be_another_windows() {
    let bus = ScriptedBus::start("text", (0, 0), as_usual);
    let alone = Served::start("alone", &bus, vec![bus.window("17")]).await;
    let observed = alone.observe().await;
    assert!(observed.accessibility_available);
    assert_eq!(observed.accessibility.len(), 2);
    alone.end().await;

    // Another window of the process, alike, and the tree of only one.
    let beside = Served::start("beside", &bus, vec![bus.window("17"), bus.window("18")]).await;
    let observed = beside.observe().await;
    assert!(!observed.accessibility_available);
    assert!(observed.accessibility.is_empty());
    let limitation = observed.accessibility_limitation.unwrap();
    assert!(
        limitation.contains("may be another window of the process"),
        "{limitation}"
    );
    beside.end().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stop_ends_an_acts_closing_read_of_the_elements() {
    let hung = Arc::new(AtomicBool::new(false));
    let bus = ScriptedBus::start("text", (0, 0), {
        let hung = hung.clone();
        move |_, _| {
            if hung.load(Ordering::Relaxed) {
                Answer::Never
            } else {
                Answer::AsUsual
            }
        }
    });
    let served = Served::start("closing", &bus, vec![bus.window("17")]).await;
    let observed = served.observe().await;
    let before = bus.calls().len();
    hung.store(true, Ordering::Relaxed);

    let act = served
        .client
        .send(ClientMessage::Act {
            request_id: RequestId::new(2),
            request: ActRequest {
                observation_id: observed.id,
                actions: vec![Action::KeyChord {
                    keys: vec!["Return".into()],
                }],
                verification: vec![],
            },
        })
        .await;
    // The closing observation has asked the application, which is silent.
    tokio::time::timeout(Duration::from_secs(30), async {
        while bus.calls().len() == before {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the closing observation reads the elements");
    served
        .client
        .request(ClientMessage::Stop {
            request_id: RequestId::new(3),
            request: StopRequest {},
        })
        .await
        .unwrap();
    let ServerMessage::Acted { result, .. } = act.response().await.unwrap() else {
        panic!("the Act was not answered");
    };
    assert_eq!(result.stop_reason, StopReason::Cancelled);
    assert_eq!(result.receipts[0].status, ReceiptStatus::Executed);
    // A read left to end by itself would give an observation that says the
    // application did not answer.
    assert!(result.observation.is_none(), "{result:?}");
    served.end().await;
}
