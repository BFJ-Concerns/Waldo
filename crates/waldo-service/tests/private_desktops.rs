//! Sessions on private desktops, proven over the controller's socket against
//! a host that hands out fake desktops: no compositor is started, so these
//! run everywhere. What a real private desktop isolates is proven by the
//! tests that start one.

use std::{
    fs,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use tokio::sync::oneshot;
use waldo_action::{ActionExecution, ActionExecutionFailure, ActionExecutor};
use waldo_controller::ExecutionToken;
use waldo_niri::{NiriSnapshot, SessionInspector};
use waldo_protocol::{
    ActRequest, Action, ActionRoute, BackendCapability, ClientId, ClientMessage, DesktopId,
    DesktopKind, DesktopSelector, EndDesktopRequest, ErrorCode, LaunchEnvironment, LogicalPoint,
    LogicalRect, Observation, ObserveRequest, OutputId, OutputState, OutputTransform,
    PrepareLaunchRequest, ProtocolError, QueryRequest, QueryResult, RequestId, ServerMessage,
    SourceSelector, StopRequest,
};
use waldo_screencopy::{Capture, CaptureError, ScreenCapturer};
use waldo_service::{
    ControllerService, DesktopBackends, PrivateDesktopHost, RunningPrivateDesktop, StoodUpDesktop,
};
use waldo_socket::ControllerClient;

static NEXT_PATH: AtomicU64 = AtomicU64::new(1);

/// A desktop with one output, named so a test can tell desktops apart.
struct OneOutput(&'static str);

impl SessionInspector for OneOutput {
    fn inspect(&self, _include_windows: bool) -> Result<NiriSnapshot, waldo_niri::InspectionError> {
        let mut snapshot = NiriSnapshot::unavailable("fake desktop");
        snapshot.outputs = vec![OutputState {
            id: OutputId(self.0.into()),
            name: self.0.into(),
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
        Ok(snapshot)
    }
}

struct BlankCapturer;

impl ScreenCapturer for BlankCapturer {
    fn available(&self) -> bool {
        true
    }

    fn capture_output(&self, _output_name: &str) -> Result<Capture, CaptureError> {
        Ok(Capture {
            png: b"fake-png".to_vec(),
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

/// Counts the actions it was given and the times its held input was
/// released, so a test can see which desktop's executor a request reached.
#[derive(Default)]
struct CountingExecutor {
    executed: AtomicU64,
    released: AtomicU64,
}

impl ActionExecutor for CountingExecutor {
    fn execute(
        &self,
        _action: &Action,
        _cancellation: &ExecutionToken,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        self.executed.fetch_add(1, Ordering::SeqCst);
        Ok(ActionRoute::NiriIpc.into())
    }

    fn release_all(&self) -> Option<String> {
        self.released.fetch_add(1, Ordering::SeqCst);
        None
    }
}

fn backends(output: &'static str, executor: Arc<CountingExecutor>) -> DesktopBackends {
    DesktopBackends {
        inspector: Arc::new(OneOutput(output)),
        capturer: Arc::new(BlankCapturer),
        accessibility: None,
        accessibility_failure: None,
        executor,
    }
}

/// What the fake host saw: each desktop's executor, the processes recorded
/// as launched, and how many desktops were ended.
#[derive(Default)]
struct HostRecord {
    executors: Mutex<Vec<Arc<CountingExecutor>>>,
    launched: Mutex<Vec<u32>>,
    ended: AtomicU64,
}

struct FakeHost(Arc<HostRecord>);

impl PrivateDesktopHost for FakeHost {
    fn capability(&self) -> BackendCapability {
        BackendCapability {
            available: true,
            version: None,
            limitation: None,
        }
    }

    fn stand_up(&self) -> Result<StoodUpDesktop, ProtocolError> {
        let executor = Arc::new(CountingExecutor::default());
        self.0.executors.lock().unwrap().push(Arc::clone(&executor));
        Ok(StoodUpDesktop {
            backends: backends("PRIVATE-1", executor),
            running: Box::new(FakeRunning(Arc::clone(&self.0))),
        })
    }
}

struct FakeRunning(Arc<HostRecord>);

impl RunningPrivateDesktop for FakeRunning {
    fn launch_environment(&self) -> LaunchEnvironment {
        let mut environment = LaunchEnvironment::default();
        environment
            .set
            .insert("WAYLAND_DISPLAY".into(), "/fake/wayland-1".into());
        environment
    }

    fn adopt_launched(&self, process: u32) {
        self.0.launched.lock().unwrap().push(process);
    }

    fn end(self: Box<Self>) -> Option<String> {
        self.0.ended.fetch_add(1, Ordering::SeqCst);
        None
    }
}

struct Served {
    path: PathBuf,
    record: Arc<HostRecord>,
    live_executor: Arc<CountingExecutor>,
    shutdown: oneshot::Sender<()>,
    task: tokio::task::JoinHandle<Result<(), waldo_service::ServiceError>>,
}

impl Served {
    fn start() -> Self {
        let path = std::env::temp_dir()
            .join(format!(
                "waldo-private-desktop-test-{}-{}",
                std::process::id(),
                NEXT_PATH.fetch_add(1, Ordering::Relaxed)
            ))
            .join("controller.sock");
        let record = Arc::new(HostRecord::default());
        let live_executor = Arc::new(CountingExecutor::default());
        let service = ControllerService::bind_with_desktops(
            &path,
            Duration::from_secs(30),
            backends("LIVE-1", Arc::clone(&live_executor)),
            Arc::new(FakeHost(Arc::clone(&record))),
        )
        .unwrap();
        let (shutdown, stopped) = oneshot::channel();
        let task = tokio::spawn(service.run_until(async {
            let _ = stopped.await;
        }));
        Self {
            path,
            record,
            live_executor,
            shutdown,
            task,
        }
    }

    async fn connect(&self) -> ControllerClient {
        ControllerClient::connect(&self.path, ClientId::new("test").unwrap())
            .await
            .unwrap()
    }

    async fn stop(self) -> Arc<HostRecord> {
        self.shutdown.send(()).unwrap();
        self.task.await.unwrap().unwrap();
        let _ = fs::remove_dir_all(self.path.parent().unwrap());
        self.record
    }
}

async fn observe(
    client: &mut ControllerClient,
    output: &str,
    desktop: Option<DesktopSelector>,
) -> Result<Observation, ProtocolError> {
    let response = client
        .request(&ClientMessage::Observe {
            request_id: RequestId::new(10),
            request: ObserveRequest {
                source: SourceSelector::Output {
                    output_id: OutputId(output.into()),
                },
                continue_from: None,
                include_accessibility: false,
                desktop,
            },
        })
        .await
        .unwrap();
    match response {
        ServerMessage::Observed { observation, .. } => Ok(observation),
        ServerMessage::Error { error, .. } => Err(error),
        other => panic!("unexpected observe response: {other:?}"),
    }
}

async fn query(client: &mut ControllerClient, desktop: Option<DesktopSelector>) -> QueryResult {
    let response = client
        .request(&ClientMessage::Query {
            request_id: RequestId::new(11),
            request: QueryRequest {
                include_windows: false,
                desktop,
            },
        })
        .await
        .unwrap();
    match response {
        ServerMessage::Queried { result, .. } => *result,
        other => panic!("unexpected query response: {other:?}"),
    }
}

/// One window-free action that needs no coordinates, grounded on `observation`.
async fn act(client: &mut ControllerClient, observation: &Observation) -> ServerMessage {
    client
        .request(&ClientMessage::Act {
            request_id: RequestId::new(12),
            request: ActRequest {
                observation_id: observation.id,
                actions: vec![Action::KeyChord {
                    keys: vec!["ctrl".into(), "a".into()],
                }],
                verification: Vec::new(),
            },
        })
        .await
        .unwrap()
}

fn existing(desktop_id: DesktopId) -> Option<DesktopSelector> {
    Some(DesktopSelector::Existing { desktop_id })
}

#[tokio::test]
async fn each_session_drives_a_private_desktop_of_its_own() {
    let served = Served::start();
    let mut first = served.connect().await;
    let mut second = served.connect().await;

    let first_seen = observe(&mut first, "PRIVATE-1", Some(DesktopSelector::Private))
        .await
        .unwrap();
    let second_seen = observe(&mut second, "PRIVATE-1", Some(DesktopSelector::Private))
        .await
        .unwrap();
    assert_ne!(first_seen.desktop_id, second_seen.desktop_id);
    // Selecting it again finds the same desktop, never a second one.
    let again = observe(&mut first, "PRIVATE-1", Some(DesktopSelector::Private))
        .await
        .unwrap();
    assert_eq!(again.desktop_id, first_seen.desktop_id);
    assert_eq!(served.record.executors.lock().unwrap().len(), 2);

    // A batch runs on the desktop its observation was taken on.
    assert!(matches!(
        act(&mut first, &first_seen).await,
        ServerMessage::Acted { .. }
    ));
    assert!(matches!(
        act(&mut second, &second_seen).await,
        ServerMessage::Acted { .. }
    ));
    {
        let executors = served.record.executors.lock().unwrap();
        assert_eq!(executors[0].executed.load(Ordering::SeqCst), 1);
        assert_eq!(executors[1].executed.load(Ordering::SeqCst), 1);
    }
    assert_eq!(served.live_executor.executed.load(Ordering::SeqCst), 0);

    // Each desktop has one driver: the second session can read the first's
    // desktop and is refused its lease.
    let reader_view = observe(&mut second, "PRIVATE-1", existing(first_seen.desktop_id))
        .await
        .unwrap();
    let ServerMessage::Error { error, .. } = act(&mut second, &reader_view).await else {
        panic!("a second driver was admitted to a driven desktop");
    };
    assert_eq!(error.code, ErrorCode::LeaseHeld);

    let listed = query(&mut second, existing(first_seen.desktop_id)).await;
    assert_eq!(listed.desktop_id, first_seen.desktop_id);
    assert_eq!(listed.outputs[0].id, OutputId("PRIVATE-1".into()));
    assert!(listed.capabilities.private_desktop.available);
    let kinds: Vec<_> = listed.desktops.iter().map(|desktop| desktop.kind).collect();
    assert_eq!(
        kinds,
        [
            DesktopKind::Live,
            DesktopKind::Private,
            DesktopKind::Private
        ]
    );
    let first_desktop = listed
        .desktops
        .iter()
        .find(|desktop| desktop.id == first_seen.desktop_id)
        .unwrap();
    assert!(first_desktop.owner.is_some());
    assert_eq!(first_desktop.driving_connection, first_desktop.owner);

    drop((first, second));
    served.stop().await;
}

#[tokio::test]
async fn a_private_desktop_stays_until_it_is_ended_and_ends_with_the_controller() {
    let served = Served::start();
    let mut owner = served.connect().await;
    let seen = observe(&mut owner, "PRIVATE-1", Some(DesktopSelector::Private))
        .await
        .unwrap();
    assert!(matches!(
        act(&mut owner, &seen).await,
        ServerMessage::Acted { .. }
    ));

    // Stop ends the driving session and leaves the desktop as it was.
    let stopped = owner
        .request(&ClientMessage::Stop {
            request_id: RequestId::new(13),
            request: StopRequest::default(),
        })
        .await
        .unwrap();
    assert!(matches!(stopped, ServerMessage::Stopped { .. }));
    assert_eq!(served.record.ended.load(Ordering::SeqCst), 0);
    // So does its owner's connection closing.
    drop(owner);
    let mut operator = served.connect().await;
    let still_there = observe(&mut operator, "PRIVATE-1", existing(seen.desktop_id))
        .await
        .unwrap();
    assert_eq!(still_there.desktop_id, seen.desktop_id);

    let ended = operator
        .request(&ClientMessage::EndDesktop {
            request_id: RequestId::new(14),
            request: EndDesktopRequest {
                desktop_id: seen.desktop_id,
            },
        })
        .await
        .unwrap();
    assert!(matches!(ended, ServerMessage::DesktopEnded { .. }));
    assert_eq!(served.record.ended.load(Ordering::SeqCst), 1);
    let gone = observe(&mut operator, "PRIVATE-1", existing(seen.desktop_id))
        .await
        .unwrap_err();
    assert_eq!(gone.code, ErrorCode::UnknownDesktop);
    // An observation of the ended desktop grounds nothing.
    let ServerMessage::Error { error, .. } = act(&mut operator, &still_there).await else {
        panic!("a batch ran on an ended desktop");
    };
    assert_eq!(error.code, ErrorCode::StaleObservation);

    // A desktop still running when the controller stops is ended with it.
    observe(&mut operator, "PRIVATE-1", Some(DesktopSelector::Private))
        .await
        .unwrap();
    drop(operator);
    let record = served.stop().await;
    assert_eq!(record.ended.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_launch_is_given_its_desktops_environment_and_recorded_there() {
    let served = Served::start();
    let mut agent = served.connect().await;
    let seen = observe(&mut agent, "PRIVATE-1", Some(DesktopSelector::Private))
        .await
        .unwrap();

    let mut launcher = served.connect().await;
    let prepare = |desktop_id| ClientMessage::PrepareLaunch {
        request_id: RequestId::new(15),
        request: PrepareLaunchRequest { desktop_id },
    };
    let ServerMessage::LaunchPrepared { result, .. } =
        launcher.request(&prepare(seen.desktop_id)).await.unwrap()
    else {
        panic!("the launch environment was refused");
    };
    assert_eq!(result.set["WAYLAND_DISPLAY"], "/fake/wayland-1");
    // The launcher is this test process, as the kernel reported it.
    assert_eq!(
        *served.record.launched.lock().unwrap(),
        [std::process::id()]
    );

    // The live desktop has no launch environment to hand out.
    let live = query(&mut launcher, Some(DesktopSelector::Live))
        .await
        .desktop_id;
    let ServerMessage::Error { error, .. } = launcher.request(&prepare(live)).await.unwrap() else {
        panic!("a launch environment was handed out for the live desktop");
    };
    assert_eq!(error.code, ErrorCode::InvalidRequest);

    drop((agent, launcher));
    served.stop().await;
}

#[tokio::test]
async fn a_request_naming_the_live_desktop_never_stands_a_private_one_up() {
    let served = Served::start();
    let mut client = served.connect().await;

    let seen = observe(&mut client, "LIVE-1", Some(DesktopSelector::Live))
        .await
        .unwrap();
    assert!(matches!(
        act(&mut client, &seen).await,
        ServerMessage::Acted { .. }
    ));

    assert_eq!(served.live_executor.executed.load(Ordering::SeqCst), 1);
    assert!(served.record.executors.lock().unwrap().is_empty());
    let listed = query(&mut client, Some(DesktopSelector::Live)).await;
    assert_eq!(listed.desktops.len(), 1);
    assert_eq!(listed.desktops[0].kind, DesktopKind::Live);
    assert_eq!(listed.desktops[0].owner, None);

    drop(client);
    served.stop().await;
}

#[tokio::test]
async fn a_request_naming_no_desktop_is_about_the_callers_private_desktop() {
    let served = Served::start();
    let mut client = served.connect().await;

    let listed = query(&mut client, None).await;
    let private = listed
        .desktops
        .iter()
        .find(|desktop| desktop.id == listed.desktop_id)
        .unwrap();
    assert_eq!(private.kind, DesktopKind::Private);
    assert_eq!(listed.outputs[0].id, OutputId("PRIVATE-1".into()));

    // Observe naming none finds the same desktop, and naming `private`
    // finds it again: one private desktop for the session, never a second.
    let seen = observe(&mut client, "PRIVATE-1", None).await.unwrap();
    assert_eq!(seen.desktop_id, listed.desktop_id);
    let named = observe(&mut client, "PRIVATE-1", Some(DesktopSelector::Private))
        .await
        .unwrap();
    assert_eq!(named.desktop_id, listed.desktop_id);
    assert_eq!(served.record.executors.lock().unwrap().len(), 1);

    // A batch grounded on it runs there, and the live desktop is untouched.
    assert!(matches!(
        act(&mut client, &seen).await,
        ServerMessage::Acted { .. }
    ));
    assert_eq!(
        served.record.executors.lock().unwrap()[0]
            .executed
            .load(Ordering::SeqCst),
        1
    );
    assert_eq!(served.live_executor.executed.load(Ordering::SeqCst), 0);

    drop(client);
    served.stop().await;
}

#[tokio::test]
async fn stop_reports_every_session_it_released() {
    let served = Served::start();
    let mut client = served.connect().await;
    let private = observe(&mut client, "PRIVATE-1", None).await.unwrap();
    let live = observe(&mut client, "LIVE-1", Some(DesktopSelector::Live))
        .await
        .unwrap();
    for observation in [&private, &live] {
        assert!(matches!(
            act(&mut client, observation).await,
            ServerMessage::Acted { .. }
        ));
    }
    let driven: Vec<_> = query(&mut client, None)
        .await
        .desktops
        .into_iter()
        .filter_map(|desktop| Some((desktop.id, desktop.driving_session?)))
        .collect();
    assert_eq!(driven.len(), 2);

    let ServerMessage::Stopped { result, .. } = client
        .request(&ClientMessage::Stop {
            request_id: RequestId::new(16),
            request: StopRequest::default(),
        })
        .await
        .unwrap()
    else {
        panic!("Stop did not answer");
    };
    let mut released: Vec<_> = result
        .released_sessions
        .iter()
        .map(|session| (session.desktop_id, session.driving_session))
        .collect();
    released.sort();
    assert_eq!(released, driven);
    assert!(
        query(&mut client, None)
            .await
            .desktops
            .iter()
            .all(|desktop| desktop.driving_session.is_none())
    );

    // A caller driving nothing is told it released nothing.
    let ServerMessage::Stopped { result, .. } = client
        .request(&ClientMessage::Stop {
            request_id: RequestId::new(17),
            request: StopRequest::default(),
        })
        .await
        .unwrap()
    else {
        panic!("Stop did not answer");
    };
    assert!(result.released_sessions.is_empty());

    drop(client);
    served.stop().await;
}

#[tokio::test]
async fn a_stop_from_a_connection_driving_nothing_leaves_the_live_drivers_input() {
    let served = Served::start();
    let mut driver = served.connect().await;
    let mut bystander = served.connect().await;
    let seen = observe(&mut driver, "LIVE-1", Some(DesktopSelector::Live))
        .await
        .unwrap();
    assert!(matches!(
        act(&mut driver, &seen).await,
        ServerMessage::Acted { .. }
    ));
    let released_before = served.live_executor.released.load(Ordering::SeqCst);

    let ServerMessage::Error { error, .. } = bystander
        .request(&ClientMessage::Stop {
            request_id: RequestId::new(18),
            request: StopRequest::default(),
        })
        .await
        .unwrap()
    else {
        panic!("a Stop from a connection driving nothing was accepted");
    };
    assert_eq!(error.code, ErrorCode::NotLeaseOwner);
    assert_eq!(
        served.live_executor.released.load(Ordering::SeqCst),
        released_before
    );
    let listed = query(&mut bystander, Some(DesktopSelector::Live)).await;
    assert_eq!(
        listed.driving_connection,
        listed.desktops[0].driving_connection
    );
    assert!(listed.driving_session.is_some());

    // With the live desktop undriven, such a Stop releases its input.
    let ServerMessage::Stopped { .. } = driver
        .request(&ClientMessage::Stop {
            request_id: RequestId::new(19),
            request: StopRequest::default(),
        })
        .await
        .unwrap()
    else {
        panic!("the driver's Stop was refused");
    };
    let released_before = served.live_executor.released.load(Ordering::SeqCst);
    let ServerMessage::Stopped { result, .. } = bystander
        .request(&ClientMessage::Stop {
            request_id: RequestId::new(20),
            request: StopRequest::default(),
        })
        .await
        .unwrap()
    else {
        panic!("a Stop with nobody driving was refused");
    };
    assert!(result.released_sessions.is_empty());
    assert_eq!(
        served.live_executor.released.load(Ordering::SeqCst),
        released_before + 1
    );

    drop((driver, bystander));
    served.stop().await;
}
