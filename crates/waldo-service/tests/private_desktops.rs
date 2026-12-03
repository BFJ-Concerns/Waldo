//! Sessions on private desktops, proven over the controller's socket against
//! a host that hands out fake desktops: no compositor is started, so these
//! run everywhere. What a real private desktop isolates is proven by the
//! tests that start one.

use std::{
    fs,
    path::PathBuf,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    time::Duration,
};

use base64::{Engine, engine::general_purpose::STANDARD};
use tokio::sync::{Notify, oneshot};
use waldo_action::{ActionExecution, ActionExecutionFailure, ActionExecutor};
use waldo_controller::ExecutionToken;
use waldo_niri::{NiriSnapshot, SessionInspector};
use waldo_protocol::{
    ActRequest, Action, ActionRoute, BackendCapability, ClientId, ClientMessage, DesktopId,
    DesktopKind, DesktopSelector, EndDesktopRequest, ErrorCode, HandoverRequest, LaunchEnvironment,
    LogicalPoint, LogicalRect, Observation, ObserveRequest, OutputId, OutputState, OutputTransform,
    PrepareLaunchRequest, ProtocolError, QueryRequest, QueryResult, ReceiptStatus, ReleasedSession,
    RequestId, ServerMessage, SourceSelector, StopRequest,
};
use waldo_screencopy::{Capture, CaptureError, ScreenCapturer};
use waldo_service::{
    ControllerService, DesktopBackends, PrivateDesktopHost, RunningPrivateDesktop, StoodUpDesktop,
};
use waldo_socket::{ControllerClient, PipelinedControllerClient};

static NEXT_PATH: AtomicU64 = AtomicU64::new(1);

/// A desktop with one output, named so a test can tell desktops apart.
struct OneOutput(String);

impl SessionInspector for OneOutput {
    fn inspect(&self, _include_windows: bool) -> Result<NiriSnapshot, waldo_niri::InspectionError> {
        let mut snapshot = NiriSnapshot::unavailable("fake desktop");
        snapshot.outputs = vec![OutputState {
            id: OutputId(self.0.clone()),
            name: self.0.clone(),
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
        snapshot.capabilities.x11 = BackendCapability::unavailable("ordinary inspection");
        Ok(snapshot)
    }

    fn inspect_for_query(
        &self,
        include_windows: bool,
    ) -> Result<NiriSnapshot, waldo_niri::InspectionError> {
        assert_eq!(self.0, "LIVE-1", "only live Query probes for X11");
        let mut snapshot = self.inspect(include_windows)?;
        snapshot.capabilities.x11 = BackendCapability {
            available: true,
            version: None,
            limitation: None,
        };
        Ok(snapshot)
    }
}

struct DesktopCapturer(String);

impl ScreenCapturer for DesktopCapturer {
    fn available(&self) -> bool {
        true
    }

    fn capture_output(&self, output_name: &str) -> Result<Capture, CaptureError> {
        if output_name != self.0 {
            return Err(CaptureError::OutputMissing(output_name.into()));
        }
        Ok(Capture {
            png: self.0.as_bytes().to_vec(),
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

/// Records the actual batch actions and cleanup calls for one desktop.
#[derive(Default)]
struct CountingExecutor {
    actions: Mutex<Vec<Action>>,
    released: AtomicU64,
    overlap: Option<Arc<Overlap>>,
    ending: Option<Arc<EndingGate>>,
}

struct EndingGate {
    entered: Notify,
    cancelled: Notify,
    proceed: Mutex<mpsc::Receiver<()>>,
}

#[derive(Default)]
struct Overlap {
    entered: Mutex<usize>,
    changed: Condvar,
}

impl ActionExecutor for CountingExecutor {
    fn execute(
        &self,
        action: &Action,
        cancellation: &ExecutionToken,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        self.actions.lock().unwrap().push(action.clone());
        if let Some(ending) = &self.ending {
            ending.entered.notify_one();
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !cancellation.is_cancelled() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "ending never cancelled the action"
                );
                std::thread::sleep(Duration::from_millis(2));
            }
            ending.cancelled.notify_one();
            ending
                .proceed
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
        }
        if let Some(overlap) = &self.overlap {
            let mut entered = overlap.entered.lock().unwrap();
            *entered += 1;
            overlap.changed.notify_all();
            let (entered, _) = overlap
                .changed
                .wait_timeout_while(entered, Duration::from_secs(5), |entered| *entered < 3)
                .unwrap();
            if *entered < 3 {
                return Err(ActionExecutionFailure::not_executed(
                    ProtocolError::internal("three batches did not reach their executors together"),
                ));
            }
        }
        Ok(ActionRoute::NiriIpc.into())
    }

    fn release_all(&self) -> Option<String> {
        self.released.fetch_add(1, Ordering::SeqCst);
        None
    }
}

fn backends(output: &str, executor: Arc<CountingExecutor>) -> DesktopBackends {
    DesktopBackends {
        inspector: Arc::new(OneOutput(output.into())),
        capturer: Arc::new(DesktopCapturer(output.into())),
        accessibility: None,
        accessibility_failure: None,
        executor,
    }
}

#[derive(Default)]
struct HostRecord {
    desktops: Mutex<Vec<Arc<PrivateRecord>>>,
    overlap: Option<Arc<Overlap>>,
    ending: Option<Arc<EndingGate>>,
}

struct PrivateRecord {
    number: usize,
    executor: Arc<CountingExecutor>,
    launched: Mutex<Vec<u32>>,
    ended: AtomicU64,
}

impl HostRecord {
    fn desktop(&self, number: usize) -> Arc<PrivateRecord> {
        Arc::clone(&self.desktops.lock().unwrap()[number - 1])
    }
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
        let mut desktops = self.0.desktops.lock().unwrap();
        let desktop = Arc::new(PrivateRecord {
            number: desktops.len() + 1,
            executor: Arc::new(CountingExecutor {
                overlap: self.0.overlap.clone(),
                ending: self.0.ending.clone(),
                ..CountingExecutor::default()
            }),
            launched: Mutex::default(),
            ended: AtomicU64::new(0),
        });
        let backends = backends(
            &format!("PRIVATE-{}", desktop.number),
            Arc::clone(&desktop.executor),
        );
        desktops.push(Arc::clone(&desktop));
        Ok(StoodUpDesktop {
            backends,
            running: Box::new(FakeRunning(desktop)),
        })
    }
}

struct FakeRunning(Arc<PrivateRecord>);

impl RunningPrivateDesktop for FakeRunning {
    fn launch_environment(&self) -> LaunchEnvironment {
        let mut environment = LaunchEnvironment::default();
        environment.set.insert(
            "WAYLAND_DISPLAY".into(),
            format!("/fake/wayland-{}", self.0.number),
        );
        environment
    }

    fn adopt_launched(&self, process: u32) -> std::io::Result<()> {
        self.0.launched.lock().unwrap().push(process);
        Ok(())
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
        Self::with_host(HostRecord::default())
    }

    fn with_host(record: HostRecord) -> Self {
        let path = std::env::temp_dir()
            .join(format!(
                "waldo-private-desktop-test-{}-{}",
                std::process::id(),
                NEXT_PATH.fetch_add(1, Ordering::Relaxed)
            ))
            .join("controller.sock");
        let record = Arc::new(record);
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
        ServerMessage::Observed { observation, .. } => {
            assert_frame(&observation, output);
            Ok(observation)
        }
        ServerMessage::Error { error, .. } => Err(error),
        other => panic!("unexpected observe response: {other:?}"),
    }
}

#[tokio::test]
async fn query_reports_live_inspection_and_the_private_desktops_recorded_x11() {
    let service = Served::start();
    let mut client = service.connect().await;

    let live = query(&mut client, Some(DesktopSelector::Live)).await;
    assert!(live.capabilities.x11.available);
    let private = query(&mut client, Some(DesktopSelector::Private)).await;
    assert_eq!(
        private.capabilities.x11,
        BackendCapability::unavailable("this private desktop has no X11 display")
    );

    service.stop().await;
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
    chord_on(client, observation, "a").await
}

fn chord(key: &str) -> Action {
    Action::KeyChord {
        keys: vec!["ctrl".into(), key.into()],
    }
}

async fn chord_on(
    client: &mut ControllerClient,
    observation: &Observation,
    key: &str,
) -> ServerMessage {
    client
        .request(&ClientMessage::Act {
            request_id: RequestId::new(12),
            request: ActRequest {
                observation_id: observation.id,
                actions: vec![chord(key)],
                verification: Vec::new(),
            },
        })
        .await
        .unwrap()
}

fn assert_frame(observation: &Observation, output: &str) {
    assert_eq!(observation.stable_output_id.0, output);
    assert_eq!(
        STANDARD.decode(&observation.image.data_base64).unwrap(),
        output.as_bytes()
    );
}

fn assert_act(response: ServerMessage, before: &Observation) {
    let ServerMessage::Acted { result, .. } = response else {
        panic!("Act failed: {response:?}");
    };
    assert_eq!(result.first_not_executed, None, "{:?}", result.receipts);
    assert_eq!(result.receipts.len(), 1);
    assert_eq!(result.receipts[0].status, ReceiptStatus::Executed);
    let after = result.observation.expect("Act returns a frame");
    assert_eq!(after.desktop_id, before.desktop_id);
    assert_frame(&after, &before.stable_output_id.0);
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
    let second_seen = observe(&mut second, "PRIVATE-2", Some(DesktopSelector::Private))
        .await
        .unwrap();
    assert_ne!(first_seen.desktop_id, second_seen.desktop_id);
    // Selecting it again finds the same desktop, never a second one.
    let again = observe(&mut first, "PRIVATE-1", Some(DesktopSelector::Private))
        .await
        .unwrap();
    assert_eq!(again.desktop_id, first_seen.desktop_id);
    assert_eq!(served.record.desktops.lock().unwrap().len(), 2);

    assert_act(act(&mut first, &first_seen).await, &first_seen);
    assert_act(chord_on(&mut second, &second_seen, "b").await, &second_seen);
    assert_eq!(
        *served.record.desktop(1).executor.actions.lock().unwrap(),
        [chord("a")]
    );
    assert_eq!(
        *served.record.desktop(2).executor.actions.lock().unwrap(),
        [chord("b")]
    );
    assert!(served.live_executor.actions.lock().unwrap().is_empty());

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

    let mut neighbour = served.connect().await;
    let other = observe(&mut neighbour, "PRIVATE-2", None).await.unwrap();
    assert_act(chord_on(&mut neighbour, &other, "b").await, &other);

    // Stop ends the driving session and leaves the desktop as it was.
    let stopped = owner
        .request(&ClientMessage::Stop {
            request_id: RequestId::new(13),
            request: StopRequest::default(),
        })
        .await
        .unwrap();
    assert!(matches!(stopped, ServerMessage::Stopped { .. }));
    assert_eq!(
        served
            .record
            .desktop(1)
            .executor
            .released
            .load(Ordering::SeqCst),
        1
    );
    assert_eq!(
        served
            .record
            .desktop(2)
            .executor
            .released
            .load(Ordering::SeqCst),
        0
    );
    assert_eq!(served.live_executor.released.load(Ordering::SeqCst), 0);
    assert_eq!(served.record.desktop(1).ended.load(Ordering::SeqCst), 0);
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
    assert_eq!(served.record.desktop(1).ended.load(Ordering::SeqCst), 1);
    assert_eq!(served.record.desktop(2).ended.load(Ordering::SeqCst), 0);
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
    assert_eq!(
        query(&mut operator, existing(other.desktop_id))
            .await
            .outputs[0]
            .id
            .0,
        "PRIVATE-2"
    );
    drop((operator, neighbour));
    let record = served.stop().await;
    assert_eq!(record.desktop(1).ended.load(Ordering::SeqCst), 1);
    assert_eq!(record.desktop(2).ended.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_launch_is_given_its_desktops_environment_and_recorded_there() {
    let served = Served::start();
    let mut agent = served.connect().await;
    assert_eq!(query(&mut agent, None).await.outputs[0].id.0, "PRIVATE-1");
    let mut other = served.connect().await;
    let target = query(&mut other, None).await;

    let mut launcher = served.connect().await;
    let prepare = |desktop_id| ClientMessage::PrepareLaunch {
        request_id: RequestId::new(15),
        request: PrepareLaunchRequest { desktop_id },
    };
    let ServerMessage::LaunchPrepared { result, .. } =
        launcher.request(&prepare(target.desktop_id)).await.unwrap()
    else {
        panic!("the launch environment was refused");
    };
    assert_eq!(result.set["WAYLAND_DISPLAY"], "/fake/wayland-2");
    // The launcher is this test process, as the kernel reported it.
    assert_eq!(
        *served.record.desktop(2).launched.lock().unwrap(),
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

    assert!(served.record.desktop(1).launched.lock().unwrap().is_empty());
    drop((agent, other, launcher));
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

    assert_eq!(*served.live_executor.actions.lock().unwrap(), [chord("a")]);
    assert!(served.record.desktops.lock().unwrap().is_empty());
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
    assert_eq!(served.record.desktops.lock().unwrap().len(), 1);

    // A batch grounded on it runs there, and the live desktop is untouched.
    assert!(matches!(
        act(&mut client, &seen).await,
        ServerMessage::Acted { .. }
    ));
    assert_eq!(
        *served.record.desktop(1).executor.actions.lock().unwrap(),
        [chord("a")]
    );
    assert!(served.live_executor.actions.lock().unwrap().is_empty());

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
async fn three_private_desktop_batches_reach_their_own_executors_together() {
    let served = Served::with_host(HostRecord {
        overlap: Some(Arc::new(Overlap::default())),
        ..HostRecord::default()
    });
    let mut first = served.connect().await;
    let mut second = served.connect().await;
    let mut third = served.connect().await;
    let one = observe(&mut first, "PRIVATE-1", None).await.unwrap();
    let two = observe(&mut second, "PRIVATE-2", None).await.unwrap();
    let three = observe(&mut third, "PRIVATE-3", None).await.unwrap();
    assert_ne!(one.desktop_id, two.desktop_id);
    assert_ne!(one.desktop_id, three.desktop_id);
    assert_ne!(two.desktop_id, three.desktop_id);

    let (a, b, c) = tokio::join!(
        chord_on(&mut first, &one, "a"),
        chord_on(&mut second, &two, "b"),
        chord_on(&mut third, &three, "c"),
    );
    for (number, key, response, before) in [(1, "a", a, one), (2, "b", b, two), (3, "c", c, three)]
    {
        assert_act(response, &before);
        assert_eq!(
            *served
                .record
                .desktop(number)
                .executor
                .actions
                .lock()
                .unwrap(),
            [chord(key)]
        );
    }
    assert!(served.live_executor.actions.lock().unwrap().is_empty());

    // A caller with no grant cannot release any of the three drivers.
    let mut bystander = served.connect().await;
    let ServerMessage::Stopped { result, .. } = bystander
        .request(&ClientMessage::Stop {
            request_id: RequestId::new(18),
            request: StopRequest::default(),
        })
        .await
        .unwrap()
    else {
        panic!("Stop did not answer");
    };
    assert!(result.released_sessions.is_empty());
    for number in 1..=3 {
        assert_eq!(
            served
                .record
                .desktop(number)
                .executor
                .released
                .load(Ordering::SeqCst),
            0
        );
    }
    assert_eq!(served.live_executor.released.load(Ordering::SeqCst), 0);

    drop((first, second, third, bystander));
    served.stop().await;
}

#[tokio::test]
async fn an_unqualified_handover_transfers_only_a_sole_lease() {
    let served = Served::start();
    let mut owner = served.connect().await;
    let mut target = served.connect().await;
    let target_id = target.connection_id();
    let owner_id = owner.connection_id();
    let private = query(&mut owner, None).await;
    let ground = observe(&mut owner, "PRIVATE-1", existing(private.desktop_id))
        .await
        .unwrap();
    assert_act(act(&mut owner, &ground).await, &ground);
    let before = query(&mut owner, existing(private.desktop_id)).await;

    let handover = |target| ClientMessage::Handover {
        request_id: RequestId::new(15),
        request: HandoverRequest {
            target,
            desktop: None,
        },
    };
    let response = owner.request(&handover(target_id)).await.unwrap();
    let ServerMessage::HandedOver { result, .. } = response else {
        panic!("sole private lease did not transfer: {response:?}");
    };
    assert_eq!(Some(result.previous_session), before.driving_session);
    assert_eq!(result.owner, target_id);
    let transferred = query(&mut target, existing(private.desktop_id)).await;
    assert_eq!(transferred.driving_session, Some(result.driving_session));
    assert_eq!(transferred.driving_connection, Some(target_id));

    let live_ground = observe(&mut target, "LIVE-1", Some(DesktopSelector::Live))
        .await
        .unwrap();
    assert_act(act(&mut target, &live_ground).await, &live_ground);
    let live = query(&mut target, Some(DesktopSelector::Live)).await;
    let response = target.request(&handover(owner_id)).await.unwrap();
    assert!(matches!(response, ServerMessage::Error { error, .. }
        if error.code == ErrorCode::InvalidRequest && error.message.contains("several desktops")));
    for before in [transferred, live] {
        let after = query(&mut owner, existing(before.desktop_id)).await;
        assert_eq!(after.driving_session, before.driving_session);
        assert_eq!(after.driving_connection, Some(target_id));
    }
    served.stop().await;
}

#[tokio::test]
async fn stop_waits_for_a_lease_already_ending_with_its_desktop() {
    let (proceed, held) = mpsc::channel();
    let ending = Arc::new(EndingGate {
        entered: Notify::new(),
        cancelled: Notify::new(),
        proceed: Mutex::new(held),
    });
    let served = Served::with_host(HostRecord {
        ending: Some(Arc::clone(&ending)),
        ..HostRecord::default()
    });
    let owner = PipelinedControllerClient::connect(&served.path, ClientId::new("driver").unwrap())
        .await
        .unwrap();
    let response = owner
        .request(ClientMessage::Observe {
            request_id: RequestId::new(20),
            request: ObserveRequest {
                source: SourceSelector::Output {
                    output_id: OutputId("PRIVATE-1".into()),
                },
                continue_from: None,
                include_accessibility: false,
                desktop: Some(DesktopSelector::Private),
            },
        })
        .await
        .unwrap();
    let ServerMessage::Observed { observation, .. } = response else {
        panic!("test observation failed: {response:?}");
    };
    let batch = {
        let owner = owner.clone();
        tokio::spawn(async move {
            owner
                .request(ClientMessage::Act {
                    request_id: RequestId::new(21),
                    request: ActRequest {
                        observation_id: observation.id,
                        actions: vec![chord("a")],
                        verification: vec![],
                    },
                })
                .await
                .unwrap()
        })
    };
    let wait = Duration::from_secs(5);
    tokio::time::timeout(wait, ending.entered.notified())
        .await
        .expect("action never started");
    let mut operator = served.connect().await;
    let desktop_id = observation.desktop_id;
    let driving_session = query(&mut operator, existing(desktop_id))
        .await
        .driving_session
        .unwrap();
    let end = tokio::spawn(async move {
        operator
            .request(&ClientMessage::EndDesktop {
                request_id: RequestId::new(22),
                request: EndDesktopRequest { desktop_id },
            })
            .await
            .unwrap()
    });
    tokio::time::timeout(wait, ending.cancelled.notified())
        .await
        .expect("desktop end never began");
    let stop = owner.request(ClientMessage::Stop {
        request_id: RequestId::new(23),
        request: StopRequest::default(),
    });
    tokio::pin!(stop);
    let premature = tokio::time::timeout(Duration::from_millis(200), &mut stop).await;
    proceed.send(()).unwrap();
    assert!(
        premature.is_err(),
        "Stop answered before the lease ending finished: {premature:?}"
    );

    let stopped = tokio::time::timeout(wait, stop).await.unwrap().unwrap();
    let ServerMessage::Stopped { result, .. } = stopped else {
        panic!("Stop failed: {stopped:?}");
    };
    assert_eq!(
        result.released_sessions,
        [ReleasedSession {
            desktop_id,
            driving_session
        }]
    );
    assert_eq!(
        served
            .record
            .desktop(1)
            .executor
            .released
            .load(Ordering::SeqCst),
        1
    );
    assert!(
        matches!(tokio::time::timeout(wait, end).await.unwrap().unwrap(),
        ServerMessage::DesktopEnded { result, .. } if result.desktop_id == desktop_id)
    );
    let batch = tokio::time::timeout(wait, batch).await.unwrap().unwrap();
    assert_eq!(batch.request_id(), Some(RequestId::new(21)));
    served.stop().await;
}
