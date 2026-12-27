//! The real daemon and backends, with a disposable nested compositor even
//! for the daemon's ambient desktop.

use std::{
    env,
    ffi::OsStr,
    fs,
    io::Write,
    os::unix::fs::{DirBuilderExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use base64::{Engine, engine::general_purpose::STANDARD};
use image::Rgb;
use waldo_action::{ActionExecution, ActionExecutor as _};
use waldo_clipboard::ClipboardExecutor;
use waldo_endpoints::DesktopEndpoints;
use waldo_private_desktop::{DesktopSpec, PREREQUISITES, PrivateDesktop};
use waldo_protocol::{
    AccessibilityNode, AccessibilityOperation, ActRequest, ActResult, Action, ActionOutput,
    ApplicationOutcome, ClientId, ClientMessage, DesktopId, DesktopSelector, ElementHandle,
    EndDesktopRequest, ErrorCode, InputState, LogicalPoint, LogicalRect, MAX_ACTION_DURATION_MS,
    Observation, ObserveRequest, PointerButton, Predicate, QueryRequest, QueryResult,
    ReceiptStatus, RequestId, SCHEMA_MAJOR_VERSION, ServerMessage, SourceSelector, StopReason,
    StopRequest, WindowId, WindowOperation, WindowState, WorkspaceOperation,
};
use waldo_socket::{ControllerClient, read_message, write_message};

#[path = "common/retrying.rs"]
mod retrying;
use retrying::request_retrying;
#[path = "common/x11_files.rs"]
mod x11_files;
use x11_files::X11File;

const FIXTURE_DEADLINE: Duration = Duration::from_secs(60);
// A held process can span input on all three desktops and the first two
// replies. Keep the request deadline beyond the predicate deadline.
const REQUEST_DEADLINE: Duration = Duration::from_secs(150);
const CLIPBOARD_MIME: &str = "text/plain;charset=utf-8";

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new(prefix: &str) -> Self {
        let path = env::temp_dir().join(format!("{prefix}-{}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        Self(path)
    }

    /// Where a window of the test keeps the record `name` of what reached
    /// it: in memory, since a window that waits for a busy disk to take its
    /// record answers nobody meanwhile.
    fn record(&self, name: &str) -> PathBuf {
        let records = self.records();
        fs::create_dir_all(&records).unwrap();
        records.join(name)
    }

    fn records(&self) -> PathBuf {
        let runtime = env::var_os("XDG_RUNTIME_DIR").expect("a systemd user manager sets it");
        Path::new(&runtime).join(self.0.file_name().unwrap())
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
        if env::var_os("XDG_RUNTIME_DIR").is_some() {
            let _ = fs::remove_dir_all(self.records());
        }
    }
}

struct Process(Child);

impl Process {
    async fn wait(&mut self) -> ExitStatus {
        eventually("process to exit", || self.0.try_wait().unwrap()).await
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

async fn eventually<T>(description: &str, mut check: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + FIXTURE_DEADLINE;
    loop {
        if let Some(value) = check() {
            return value;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {description}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn request(client: &mut ControllerClient, message: ClientMessage) -> ServerMessage {
    tokio::time::timeout(REQUEST_DEADLINE, client.request(&message))
        .await
        .unwrap_or_else(|_| panic!("timed out: {message:?}"))
        .unwrap()
}

/// [`request_retrying`], held to the deadlines of a request and a fixture.
async fn request_patiently(client: &mut ControllerClient, message: ClientMessage) -> ServerMessage {
    tokio::time::timeout(
        FIXTURE_DEADLINE + REQUEST_DEADLINE,
        request_retrying(client, &message),
    )
    .await
    .unwrap_or_else(|_| panic!("timed out: {message:?}"))
}

async fn query(client: &mut ControllerClient, desktop: Option<DesktopSelector>) -> QueryResult {
    let reply = request_patiently(
        client,
        ClientMessage::Query {
            request_id: RequestId::new(2),
            request: QueryRequest {
                include_windows: true,
                ..QueryRequest::new(desktop)
            },
        },
    )
    .await;
    let ServerMessage::Queried { result, .. } = reply else {
        panic!("Query failed: {reply:?}");
    };
    *result
}

async fn end_desktop(client: &mut ControllerClient, desktop_id: DesktopId) {
    let reply = request(
        client,
        ClientMessage::EndDesktop {
            request_id: RequestId::new(5),
            request: EndDesktopRequest { desktop_id },
        },
    )
    .await;
    let ServerMessage::DesktopEnded { result, .. } = reply else {
        panic!("EndDesktop failed: {reply:?}");
    };
    assert_eq!(result.desktop_id, desktop_id);
    assert_eq!(result.cleanup_limitation, None);
}

async fn observe(client: &mut ControllerClient, desktop: &QueryResult) -> Observation {
    observe_elements(client, desktop, None).await
}

/// Observes the desktop's output, reading the elements of `window`, or of
/// the focused window where none is named.
async fn observe_elements(
    client: &mut ControllerClient,
    desktop: &QueryResult,
    window: Option<&WindowId>,
) -> Observation {
    let reply = request_patiently(client, observe_output(desktop, window)).await;
    let ServerMessage::Observed { observation, .. } = reply else {
        panic!("Observe failed: {reply:?}");
    };
    assert_eq!(observation.desktop_id, desktop.desktop_id);
    observation
}

/// The request [`observe_elements`] makes.
fn observe_output(desktop: &QueryResult, window: Option<&WindowId>) -> ClientMessage {
    ClientMessage::Observe {
        request_id: RequestId::new(3),
        request: ObserveRequest {
            include_accessibility: true,
            accessibility_window: window.cloned(),
            ..ObserveRequest::new(
                SourceSelector::Output {
                    output_id: desktop.outputs[0].id.clone(),
                },
                Some(DesktopSelector::Existing {
                    desktop_id: desktop.desktop_id,
                }),
            )
        },
    }
}

async fn act(
    client: &mut ControllerClient,
    before: &Observation,
    actions: Vec<Action>,
) -> ActResult {
    let action_count = actions.len();
    let result = send_act(client, before, actions).await;
    assert_executed(&result, action_count);
    result
}

async fn send_act(
    client: &mut ControllerClient,
    before: &Observation,
    actions: Vec<Action>,
) -> ActResult {
    let reply = request_patiently(
        client,
        ClientMessage::Act {
            request_id: RequestId::new(4),
            request: ActRequest::new(before.id, actions),
        },
    )
    .await;
    let ServerMessage::Acted { result, .. } = reply else {
        panic!("Act failed: {reply:?}");
    };
    result
}

fn assert_executed(result: &ActResult, action_count: usize) {
    assert_eq!(result.receipts.len(), action_count, "{result:?}");
    for receipt in &result.receipts {
        assert_eq!(receipt.status, ReceiptStatus::Executed, "{receipt:?}");
    }
    assert_eq!(result.first_not_executed, None);
    assert_eq!(result.stop_reason, waldo_protocol::StopReason::Completed);
}

/// Runs [`Probe::actions`] on the probe's desktop. A compositor that is slow
/// to confirm the click's release leaves its receipt indeterminate and stops
/// the batch there, though the release was sent. What the probe records says
/// whether it arrived, and the rest of the actions then follow it.
async fn act_on_probe(
    client: &mut ControllerClient,
    desktop: &QueryResult,
    before: &Observation,
    probe: &Probe,
    gate: u32,
) -> ActResult {
    let mut actions = probe.actions(gate);
    let result = send_act(client, before, actions.clone()).await;
    let click = &result.receipts[0];
    let unconfirmed_release = click.status == ReceiptStatus::Indeterminate
        && click.error.as_ref().is_some_and(|error| {
            error
                .message
                .starts_with("confirm virtual-pointer release: ")
        });
    if !unconfirmed_release {
        assert_executed(&result, actions.len());
        return result;
    }
    eprintln!("the release on {} was not confirmed: {click:?}", probe.name);
    eventually("the unconfirmed release to arrive", || {
        probe.input().contains("release").then_some(())
    })
    .await;
    let current = observe(client, desktop).await;
    act(client, &current, actions.split_off(1)).await
}

struct Probe {
    name: &'static str,
    colour: [u8; 3],
    key: &'static str,
    position: LogicalPoint,
    log: PathBuf,
}

impl Probe {
    fn program(&self, ambient: &PrivateDesktop, mode: &str) -> Command {
        let mut command = Command::new("python3");
        let environment = ambient.launch_environment();
        for name in &environment.unset {
            command.env_remove(name);
        }
        let probe = Path::new("tests/fixtures/desktop_probe.py")
            .canonicalize()
            .expect("the nested desktop probe fixture is readable");
        command
            .envs(environment.set)
            .env("GDK_BACKEND", "wayland")
            .env("GTK_A11Y", "atspi")
            .arg(probe)
            .arg(mode);
        command
    }

    fn launch(
        &self,
        ambient: &PrivateDesktop,
        socket: &Path,
        desktop: &QueryResult,
        backend: &str,
    ) -> Process {
        self.spawn(self.launch_command(ambient, socket, desktop, backend))
    }

    fn launch_command(
        &self,
        ambient: &PrivateDesktop,
        socket: &Path,
        desktop: &QueryResult,
        backend: &str,
    ) -> Command {
        let mut command = self.program(ambient, "launch");
        command
            .env("GDK_BACKEND", backend)
            .arg(socket)
            .arg(SCHEMA_MAJOR_VERSION.to_string())
            .arg(desktop.desktop_id.to_string());
        command
    }

    fn spawn(&self, mut command: Command) -> Process {
        Process(
            command
                .arg(self.name)
                .args(self.colour.map(|value| value.to_string()))
                .arg(&self.log)
                .spawn()
                .unwrap(),
        )
    }

    fn input(&self) -> String {
        fs::read_to_string(&self.log).unwrap_or_default()
    }

    fn expected_input(&self) -> String {
        let LogicalPoint { x, y } = self.position;
        format!(
            "press 1 {x:.0} {y:.0}\nrelease 1 {x:.0} {y:.0}\nkey {}\n",
            self.key
        )
    }

    async fn assert_native_clipboard(&self) {
        fs::write(self.log.with_extension("read-clipboard"), []).unwrap();
        let contents = eventually(self.name, || {
            fs::read_to_string(self.log.with_extension("clipboard")).ok()
        })
        .await;
        assert_eq!(contents, self.name, "native clipboard on {}", self.name);
    }

    async fn descendant(&self) -> u32 {
        eventually("the probe's child PID", || {
            fs::read_to_string(self.log.with_extension("pid"))
                .ok()?
                .parse()
                .ok()
        })
        .await
    }

    fn probe_pixel(&self, frame: &Observation) -> Rgb<u8> {
        let png = STANDARD.decode(&frame.image.data_base64).unwrap();
        let image = image::load_from_memory_with_format(&png, image::ImageFormat::Png)
            .unwrap()
            .into_rgb8();
        *image.get_pixel(image.width() / 3, image.height() / 3)
    }

    fn colour_matches(&self, actual: Rgb<u8>) -> bool {
        actual
            .0
            .into_iter()
            .zip(self.colour)
            .all(|(seen, expected)| seen.abs_diff(expected) <= 3)
    }

    fn assert_frame(&self, frame: &Observation) {
        let pixel = self.probe_pixel(frame);
        assert!(
            self.colour_matches(pixel),
            "wrong frame for {}: {pixel:?}",
            self.name
        );
        assert!(
            frame.accessibility_available,
            "{:?}",
            frame.accessibility_limitation
        );
        let labels: Vec<_> = frame
            .accessibility
            .iter()
            .filter_map(|node| node.name.as_deref())
            .filter(|name| name.starts_with("Waldo probe "))
            .collect();
        assert!(
            !labels.is_empty(),
            "no accessible probe in the frame for {}",
            self.name
        );
        assert!(labels.iter().all(|label| *label == self.name), "{labels:?}");
    }

    fn actions(&self, gate: u32) -> Vec<Action> {
        vec![
            Action::PointerClick {
                position: self.position,
                button: PointerButton::Primary,
                count: 1,
            },
            Action::Key {
                key: self.key.into(),
                state: InputState::Pressed,
            },
            Action::Key {
                key: self.key.into(),
                state: InputState::Released,
            },
            Action::ClipboardWrite {
                mime_type: CLIPBOARD_MIME.into(),
                data_base64: STANDARD.encode(self.name),
            },
            Action::Wait {
                predicate: Predicate::ProcessExited { pid: gate },
                timeout_ms: MAX_ACTION_DURATION_MS,
            },
        ]
    }
}

async fn ready_frame(
    client: &mut ControllerClient,
    desktop: &QueryResult,
    probe: &Probe,
) -> Observation {
    let selection = Some(DesktopSelector::Existing {
        desktop_id: desktop.desktop_id,
    });
    let deadline = Instant::now() + FIXTURE_DEADLINE;
    loop {
        let current = query(client, selection).await;
        let titles: Vec<_> = current
            .windows
            .iter()
            .filter_map(|window| window.title.as_deref())
            .collect();
        let mut evidence = format!("windows {titles:?}");
        if titles.contains(&probe.name) {
            assert_eq!(current.windows.len(), 1, "windows on {}", probe.name);
            let frame = observe(client, desktop).await;
            let names: Vec<_> = frame
                .accessibility
                .iter()
                .filter_map(|node| node.name.as_deref())
                .collect();
            let pixel = probe.probe_pixel(&frame);
            if names.contains(&probe.name) && probe.colour_matches(pixel) {
                probe.assert_frame(&frame);
                return frame;
            }
            evidence.push_str(&format!(
                ", probe pixel {pixel:?}, AT-SPI names {names:?}, limitation {:?}",
                frame.accessibility_limitation
            ));
        }
        assert!(
            Instant::now() < deadline,
            "window, frame or AT-SPI unavailable on {} ({evidence})",
            probe.name
        );
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
}

async fn assert_clipboard(client: &mut ControllerClient, desktop: &Observation, probe: &Probe) {
    let result = act(
        client,
        desktop,
        vec![Action::ClipboardRead {
            mime_type: CLIPBOARD_MIME.into(),
        }],
    )
    .await;
    let Some(ActionOutput::Clipboard {
        data_base64, text, ..
    }) = &result.receipts[0].output
    else {
        panic!("missing clipboard payload: {:?}", result.receipts);
    };
    assert_eq!(STANDARD.decode(data_base64).unwrap(), probe.name.as_bytes());
    assert_eq!(text.as_deref(), Some(probe.name));
}

fn process_gone(pid: u32) -> bool {
    match fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat
            .rsplit_once(") ")
            .is_some_and(|(_, fields)| fields.starts_with('Z')),
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
    }
}

fn daemon_command(socket: &Path, ambient: &PrivateDesktop) -> Command {
    daemon_with_lease_timeout(socket, ambient, "60")
}

fn daemon_with_lease_timeout(socket: &Path, ambient: &PrivateDesktop, seconds: &str) -> Command {
    let endpoints = ambient.endpoints();
    let mut daemon = Command::new(env!("CARGO_BIN_EXE_waldod"));
    daemon
        .arg("--socket")
        .arg(socket)
        .args(["--idle-timeout-seconds", seconds])
        .env("WAYLAND_DISPLAY", endpoints.wayland_socket().unwrap())
        .env("NIRI_SOCKET", endpoints.niri_socket().unwrap())
        .env("DBUS_SESSION_BUS_ADDRESS", endpoints.session_bus().unwrap())
        .env("XDG_CONFIG_HOME", socket.parent().unwrap())
        .env_remove("WAYLAND_SOCKET")
        .env_remove("DISPLAY")
        .env_remove("AT_SPI_BUS_ADDRESS")
        // The paste chord is the default one, whatever runs the test.
        .env_remove("WALDO_CLIPBOARD_PASTE_CHORD")
        .stdin(Stdio::null());
    daemon
}

async fn connect_daemon(socket: &Path, name: &str) -> ControllerClient {
    eventually("waldod's socket", || socket.exists().then_some(())).await;
    ControllerClient::connect(socket, ClientId::new(name).unwrap())
        .await
        .unwrap()
}

fn test_probe(root: &TestDirectory, name: &'static str) -> Probe {
    Probe {
        name,
        colour: [22, 44, 66],
        key: "a",
        position: LogicalPoint { x: 0.0, y: 0.0 },
        log: root.record("window"),
    }
}

async fn wait_for_window(
    client: &mut ControllerClient,
    desktop: &QueryResult,
    probe: &Probe,
    app: &mut Process,
) {
    tokio::time::timeout(FIXTURE_DEADLINE, async {
        loop {
            let current = query(
                client,
                Some(DesktopSelector::Existing {
                    desktop_id: desktop.desktop_id,
                }),
            )
            .await;
            if has_window(&current, probe.name) {
                break;
            }
            assert_eq!(app.0.try_wait().unwrap(), None, "{} exited", probe.name);
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{} did not open on {}", probe.name, desktop.desktop_id));
}

fn has_window(desktop: &QueryResult, title: &str) -> bool {
    desktop
        .windows
        .iter()
        .any(|window| window.title.as_deref() == Some(title))
}

#[tokio::test]
async fn missing_programs_are_explained_and_prevent_private_startup() {
    let root = TestDirectory::new("wdm");
    let socket = root.0.join("controller.sock");
    // The daemon has no ambient desktop or prerequisite programs in this
    // environment, even on a machine with every prerequisite installed.
    let _daemon = Process(
        Command::new(env!("CARGO_BIN_EXE_waldod"))
            .args([
                "--socket",
                socket.to_str().unwrap(),
                "--idle-timeout-seconds",
                "60",
            ])
            .env_clear()
            .env("PATH", &root.0)
            .stdin(Stdio::null())
            .spawn()
            .unwrap(),
    );
    eventually("waldod's socket", || socket.exists().then_some(())).await;
    let (hello, response) = tokio::time::timeout(Duration::from_secs(30), async {
        let mut client = tokio::net::UnixStream::connect(&socket).await.unwrap();
        write_message(
            &mut client,
            &ClientMessage::Hello {
                request_id: RequestId::new(1),
                schema_major: SCHEMA_MAJOR_VERSION,
                client_id: ClientId::new("missing-programs").unwrap(),
            },
        )
        .await
        .unwrap();
        let hello: ServerMessage = read_message(&mut client).await.unwrap();
        write_message(
            &mut client,
            &ClientMessage::Query {
                request_id: RequestId::new(2),
                request: QueryRequest::new(Some(DesktopSelector::Private {})),
            },
        )
        .await
        .unwrap();
        (hello, read_message(&mut client).await.unwrap())
    })
    .await
    .expect("daemon never answered");
    let ServerMessage::Connected { capabilities, .. } = hello else {
        panic!("Hello failed: {hello:?}");
    };
    let capability = capabilities.private_desktop;
    assert!(!capability.available);
    let reason = capability
        .limitation
        .expect("missing prerequisites explain the refusal");
    let ServerMessage::Error { error, .. } = response else {
        panic!("started a desktop without the required programs: {response:?}");
    };
    assert_eq!(error.code, ErrorCode::UnsupportedCapability);
    assert!(
        reason.contains("Xvfb") && reason.contains("off-screen display"),
        "{reason}"
    );
    assert!(error.message.contains("Xvfb"), "{error:?}");
}

#[tokio::test]
#[ignore = "requires Niri, Xvfb, AT-SPI, GTK 4 PyGObject and a systemd user manager"]
async fn a_held_pointer_moves_and_is_released_in_the_application() {
    // Keep idle expiry outside the Stop and disconnect fixture deadlines.
    const LEASE_IDLE: Duration = Duration::from_secs(600);
    let root = TestDirectory::new("wdp");
    let ambient =
        PrivateDesktop::start(&DesktopSpec::in_directory(root.0.join("ambient"))).unwrap();
    let socket = root.0.join("controller.sock");
    let _daemon = Process(
        daemon_with_lease_timeout(&socket, &ambient, &LEASE_IDLE.as_secs().to_string())
            .spawn()
            .unwrap(),
    );
    let mut owner = connect_daemon(&socket, "pointer-owner").await;
    let desktop = query(&mut owner, None).await;
    let probe = Probe {
        position: LogicalPoint { x: 320.0, y: 330.0 },
        ..test_probe(&root, "Waldo probe held pointer")
    };
    let _app = probe.launch(&ambient, &socket, &desktop, "wayland");
    let before = ready_frame(&mut owner, &desktop, &probe).await;
    let point = |x| LogicalPoint {
        x,
        y: probe.position.y,
    };
    let button = |state| Action::PointerButton {
        button: PointerButton::Primary,
        state,
    };
    let to = point(460.0);
    let drag = vec![
        Action::PointerMoveAbsolute {
            position: probe.position,
        },
        button(InputState::Pressed),
        Action::PointerPath {
            points: vec![point(390.0), to],
            duration_ms: 180,
        },
        button(InputState::Released),
    ];
    let result = act(&mut owner, &before, drag).await;
    assert_eq!(result.stop_reason, waldo_protocol::StopReason::Completed);
    eventually("application to record motion while held", || {
        fs::read_to_string(probe.log.with_extension("drag"))
            .ok()
            .filter(|motions| {
                let mut points = motions.lines();
                points.any(|line| line == "390 330") && points.any(|line| line == "460 330")
            })
    })
    .await;
    eventually("application release at drag destination", || {
        probe.input().contains("release 1 460 330").then_some(())
    })
    .await;

    let mut first_driver = Some(owner);
    for (index, ending) in ["stop", "disconnect"].into_iter().enumerate() {
        let mut driver = match first_driver.take() {
            Some(driver) => driver,
            None => connect_daemon(&socket, "disconnect").await,
        };
        let before = observe(&mut driver, &desktop).await;
        // Space the presses out so GTK does not merge their click counts.
        let position = point(500.0 + index as f64 * 100.0);
        let sent_at = Instant::now();
        act(
            &mut driver,
            &before,
            vec![
                Action::PointerMoveAbsolute { position },
                button(InputState::Pressed),
            ],
        )
        .await;
        let press = format!("press 1 {:.0} {:.0}", position.x, position.y);
        let release = format!("release 1 {:.0} {:.0}", position.x, position.y);
        eventually("application press before ending the lease", || {
            probe.input().contains(&press).then_some(())
        })
        .await;
        assert!(!probe.input().contains(&release), "{ending}");
        if ending == "stop" {
            let response = request(
                &mut driver,
                ClientMessage::Stop {
                    request_id: RequestId::new(5),
                    request: waldo_protocol::StopRequest {},
                },
            )
            .await;
            let ServerMessage::Stopped { result, .. } = response else {
                panic!("Stop failed: {response:?}");
            };
            assert_eq!(result.released_sessions.len(), 1);
            assert_eq!(result.cleanup_limitation, None);
            eventually(ending, || probe.input().contains(&release).then_some(())).await;
        } else {
            drop(driver);
            eventually(ending, || probe.input().contains(&release).then_some(())).await;
        }
        assert!(
            sent_at.elapsed() < LEASE_IDLE,
            "{ending} reached idle expiry"
        );
    }

    // The final frame's timestamp is a lower bound on when the Act
    // finishes. Use a small crop so encoding leaves little slack between
    // that timestamp and the start of the idle interval.
    const IDLE_EXPIRY: Duration = Duration::from_secs(2);
    let idle_socket = root.0.join("idle.sock");
    let _idle_daemon = Process(
        daemon_with_lease_timeout(&idle_socket, &ambient, &IDLE_EXPIRY.as_secs().to_string())
            .spawn()
            .unwrap(),
    );
    let mut idle_driver = connect_daemon(&idle_socket, "idle").await;
    let desktop = query(&mut idle_driver, None).await;
    let idle_probe = Probe {
        position: point(700.0),
        log: root.record("idle-window"),
        ..test_probe(&root, "Waldo probe idle pointer")
    };
    let _idle_app = idle_probe.launch(&ambient, &idle_socket, &desktop, "wayland");
    let before = ready_frame(&mut idle_driver, &desktop, &idle_probe).await;
    let batch = act(
        &mut idle_driver,
        &before,
        vec![
            Action::PointerMoveAbsolute {
                position: idle_probe.position,
            },
            button(InputState::Pressed),
            Action::Capture {
                source: SourceSelector::Region {
                    output_id: desktop.outputs[0].id.clone(),
                    region: LogicalRect {
                        origin: idle_probe.position,
                        width: 32.0,
                        height: 32.0,
                    },
                },
            },
        ],
    );
    let (result, seen_at) = tokio::join!(batch, async {
        eventually("idle expiry to release the pressed button", || {
            let input = idle_probe.input();
            let press = input.find("press 1 700 330")?;
            input[press..]
                .contains("release 1 700 330")
                .then(|| SystemTime::now().duration_since(UNIX_EPOCH).unwrap())
        })
        .await
    });
    let final_frame = Duration::from_millis(result.observation.unwrap().captured_at_unix_ms);
    assert!(
        seen_at >= final_frame + IDLE_EXPIRY,
        "idle lease released early"
    );
}

#[tokio::test]
#[ignore = "requires Niri, Xvfb, AT-SPI, GTK 4 PyGObject and a systemd user manager"]
async fn paste_keeps_serving_after_a_clipboard_watcher_reads_it() {
    let root = TestDirectory::new("wdpaste");
    let ambient =
        PrivateDesktop::start(&DesktopSpec::in_directory(root.0.join("ambient"))).unwrap();
    let socket = root.0.join("controller.sock");
    // The fixture handles Control+V explicitly.
    let _daemon = Process(
        daemon_command(&socket, &ambient)
            .env(waldo_settings::CLIPBOARD_PASTE_CHORD.name, "ctrl+v")
            .spawn()
            .unwrap(),
    );
    let mut client = connect_daemon(&socket, "clipboard-watcher").await;
    let desktop = query(&mut client, Some(DesktopSelector::Live {})).await;

    for blocked in [false, true] {
        let log = root.record(if blocked { "blocked" } else { "allowed" });
        if blocked {
            fs::write(log.with_extension("block"), "").unwrap();
        }
        let environment = ambient.launch_environment();
        let mut command = Command::new("python3");
        command
            .args(["-c", include_str!("fixtures/clipboard_paste.py")])
            .arg(&log);
        for name in environment.unset {
            command.env_remove(name);
        }
        command.envs(environment.set);
        let mut app = Process(command.spawn().unwrap());
        let probe = test_probe(&root, "Waldo paste probe");
        wait_for_window(&mut client, &desktop, &probe, &mut app).await;
        let deadline = Instant::now() + FIXTURE_DEADLINE;
        let before = loop {
            let frame = observe(&mut client, &desktop).await;
            if frame.accessibility.iter().any(|node| {
                node.text.as_deref() == Some("before café after")
                    && node.states.iter().any(|state| state == "focused")
            }) {
                break frame;
            }
            assert!(app.0.try_wait().unwrap().is_none());
            assert!(
                Instant::now() < deadline,
                "focused editable field missing: {:?}",
                frame.accessibility_limitation
            );
            tokio::time::sleep(Duration::from_millis(30)).await;
        };
        let payload = "paste-λ";
        act(
            &mut client,
            &before,
            vec![Action::ClipboardWrite {
                mime_type: CLIPBOARD_MIME.into(),
                data_base64: STANDARD.encode("previous selection"),
            }],
        )
        .await;
        let observation = observe(&mut client, &desktop).await;
        let reply = request(
            &mut client,
            ClientMessage::Act {
                request_id: RequestId::new(4),
                request: ActRequest::new(
                    observation.id,
                    vec![Action::Text {
                        text: payload.into(),
                        route: waldo_protocol::TextRoutePreference::ClipboardPaste,
                    }],
                ),
            },
        )
        .await;
        let ServerMessage::Acted { result, .. } = reply else {
            panic!("paste failed: {reply:?}");
        };
        assert_eq!(
            fs::read_to_string(log.with_extension("watched")).unwrap(),
            payload
        );
        let receipt = &result.receipts[0];
        if blocked {
            assert_eq!(fs::read_to_string(&log).unwrap(), "before café after");
            assert_eq!(receipt.status, ReceiptStatus::Indeterminate, "{receipt:?}");
            let error = receipt.error.as_ref().unwrap();
            assert!(
                error
                    .message
                    .contains("could not confirm the expected text"),
                "{receipt:?}"
            );
            assert!(!error.retryable);
        } else {
            assert_eq!(
                fs::read_to_string(&log).unwrap(),
                format!("before {payload} after")
            );
            assert_eq!(receipt.status, ReceiptStatus::Executed, "{receipt:?}");
        }
        let restored = act(
            &mut client,
            &result.observation.unwrap(),
            vec![Action::ClipboardRead {
                mime_type: CLIPBOARD_MIME.into(),
            }],
        )
        .await;
        let Some(ActionOutput::Clipboard {
            data_base64, text, ..
        }) = &restored.receipts[0].output
        else {
            panic!(
                "missing restored clipboard payload: {:?}",
                restored.receipts
            );
        };
        assert_eq!(STANDARD.decode(data_base64).unwrap(), b"previous selection");
        assert_eq!(text.as_deref(), Some("previous selection"));
    }
}

/// Reads whatever is copied on a desktop, over and over, as a clipboard
/// history program does, from a process that is not the application's.
struct ClipboardHistory {
    stop: Arc<AtomicBool>,
    reads: Option<std::thread::JoinHandle<Vec<String>>>,
}

impl ClipboardHistory {
    fn start(desktop: &PrivateDesktop) -> Self {
        let clipboard = ClipboardExecutor::initialise(desktop.endpoints()).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = Arc::clone(&stop);
        let reads = std::thread::spawn(move || {
            let mut reads = Vec::new();
            while !stopping.load(Ordering::Relaxed) {
                let read = clipboard.execute(
                    &Action::ClipboardRead {
                        mime_type: CLIPBOARD_MIME.into(),
                    },
                    &waldo_controller::test_batch::token(),
                );
                if let Ok(ActionExecution {
                    output: Some(ActionOutput::Clipboard { text, .. }),
                    ..
                }) = read
                {
                    reads.extend(text);
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            reads
        });
        Self {
            stop,
            reads: Some(reads),
        }
    }

    fn end(mut self) -> Vec<String> {
        self.stop.store(true, Ordering::Relaxed);
        self.reads.take().unwrap().join().unwrap()
    }
}

impl Drop for ClipboardHistory {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// What a person had copied is put back only once the application has come to
/// its paste, though a clipboard history program has read the text long before,
/// and the application too, for a history of its own. Neither the end of the
/// lease nor a later use of the clipboard brings it back sooner.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Niri, Xvfb, AT-SPI, GTK 4 PyGObject and a systemd user manager"]
async fn an_application_that_comes_to_its_paste_late_is_never_given_what_was_copied_before() {
    const COPIED: &str = "private to the person";
    let root = TestDirectory::new("wdlate");
    let ambient =
        PrivateDesktop::start(&DesktopSpec::in_directory(root.0.join("ambient"))).unwrap();
    let socket = root.0.join("controller.sock");
    let _daemon = Process(daemon_command(&socket, &ambient).spawn().unwrap());
    let mut client = connect_daemon(&socket, "late-paste").await;
    let desktop = query(&mut client, Some(DesktopSelector::Live {})).await;
    let field = root.record("field");
    let mut app = launch_gtk(
        &ambient,
        "late_paste.py",
        &[field.as_os_str(), OsStr::new("2500")],
    );
    let probe = test_probe(&root, "Waldo late paste probe");
    wait_for_window(&mut client, &desktop, &probe, &mut app).await;
    eventually("the field to have the focus", || {
        field.exists().then_some(())
    })
    .await;
    let holds = || fs::read_to_string(&field).unwrap_or_default();

    let before = observe(&mut client, &desktop).await;
    act(
        &mut client,
        &before,
        vec![Action::ClipboardWrite {
            mime_type: CLIPBOARD_MIME.into(),
            data_base64: STANDARD.encode(COPIED),
        }],
    )
    .await;
    let history = ClipboardHistory::start(&ambient);
    let paste = |text: &str| {
        vec![Action::Text {
            text: text.into(),
            route: waldo_protocol::TextRoutePreference::ClipboardPaste,
        }]
    };

    let before = observe(&mut client, &desktop).await;
    let result = send_act(&mut client, &before, paste("first")).await;
    let receipt = &result.receipts[0];
    assert_eq!(receipt.status, ReceiptStatus::Indeterminate, "{receipt:?}");
    let error = receipt.error.as_ref().unwrap();
    assert!(
        error.message.contains("unavailable for readback"),
        "{receipt:?}"
    );

    // The lease ends before the application has come to its paste. The next
    // paste is by a client that can send a Stop while its Act runs.
    let released = request(
        &mut client,
        ClientMessage::Stop {
            request_id: RequestId::new(40),
            request: StopRequest {},
        },
    )
    .await;
    assert!(
        matches!(released, ServerMessage::Stopped { .. }),
        "{released:?}"
    );
    eventually("the first paste", || (!holds().is_empty()).then_some(())).await;
    assert_eq!(holds(), "first");
    let driver = waldo_socket::PipelinedControllerClient::connect(
        &socket,
        ClientId::new("late-paste-stop").unwrap(),
    )
    .await
    .unwrap();
    let observed = driver
        .request(observe_output(&desktop, None))
        .await
        .unwrap();
    let ServerMessage::Observed { observation, .. } = observed else {
        panic!("Observe failed: {observed:?}");
    };
    let pending = driver
        .send(ClientMessage::Act {
            request_id: RequestId::new(41),
            request: ActRequest::new(observation.id, paste("second")),
        })
        .await;
    eventually("the second paste chord", || {
        let asked = fs::read_to_string(field.with_file_name("asked")).unwrap_or_default();
        (asked.lines().count() == 2).then_some(())
    })
    .await;
    let stopped = driver
        .request(ClientMessage::Stop {
            request_id: RequestId::new(42),
            request: StopRequest {},
        })
        .await
        .unwrap();
    let ServerMessage::Stopped { result, .. } = stopped else {
        panic!("Stop failed: {stopped:?}");
    };
    assert_eq!(result.cleanup_limitation, None);
    let ServerMessage::Acted { result, .. } = pending.response().await.unwrap() else {
        panic!("the stopped Act was not answered");
    };
    let error = result.receipts[0].error.as_ref().unwrap();
    assert_eq!(error.code, ErrorCode::Cancelled, "{error:?}");
    eventually("the second paste", || (holds() != "first").then_some(())).await;
    assert_eq!(holds(), "firstsecond");

    // The next use of the clipboard comes before the third paste is asked for.
    let before = observe(&mut client, &desktop).await;
    send_act(&mut client, &before, paste("third")).await;
    let before = observe(&mut client, &desktop).await;
    let restored = act(
        &mut client,
        &before,
        vec![Action::ClipboardRead {
            mime_type: CLIPBOARD_MIME.into(),
        }],
    )
    .await;
    let Some(ActionOutput::Clipboard { text, .. }) = &restored.receipts[0].output else {
        panic!("no clipboard was read: {restored:?}");
    };
    assert_eq!(text.as_deref(), Some(COPIED));
    assert_eq!(holds(), "firstsecondthird");

    // Both histories had read each text, the application's own before the
    // field asked for it.
    let reads = history.end();
    let own = fs::read_to_string(field.with_file_name("history")).unwrap();
    for text in ["first", "second", "third"] {
        assert!(reads.iter().any(|read| read == text), "{text}: {reads:?}");
        assert!(own.lines().any(|read| read == text), "{text}: {own:?}");
    }
}

#[tokio::test]
#[ignore = "requires Niri, Xvfb, AT-SPI, GTK 4 PyGObject and a systemd user manager"]
async fn text_typed_into_a_field_settles_while_its_caret_blinks() {
    let root = TestDirectory::new("wdcaret");
    // A small output is quick to render and capture without a GPU. A caret can
    // only be told from a change where several frames see each of its blinks.
    let ambient = PrivateDesktop::start(&DesktopSpec {
        output_width: 640,
        output_height: 480,
        ..DesktopSpec::in_directory(root.0.join("ambient"))
    })
    .unwrap();
    let socket = root.0.join("controller.sock");
    let _daemon = Process(daemon_command(&socket, &ambient).spawn().unwrap());
    let mut client = connect_daemon(&socket, "caret-blink").await;
    let desktop = query(&mut client, Some(DesktopSelector::Live {})).await;

    let record = root.record("text-entry.json");
    let environment = ambient.launch_environment();
    let mut command = Command::new("python3");
    command
        .arg(
            Path::new("tests/fixtures/text_entry.py")
                .canonicalize()
                .unwrap(),
        )
        .arg(&record);
    for name in environment.unset {
        command.env_remove(name);
    }
    command.envs(environment.set).env("GTK_A11Y", "atspi");
    let mut app = Process(command.spawn().unwrap());
    let probe = test_probe(&root, "Waldo text entry probe");
    wait_for_window(&mut client, &desktop, &probe, &mut app).await;
    let ready = observe_text_of_length(&mut client, &desktop, "alpha".len()).await;

    // GTK blinks the caret of the field with the focus, so its pixels go on
    // changing once the text is in. The keys go in by the virtual keyboard,
    // as a person's do.
    let mut actions = [InputState::Pressed, InputState::Released]
        .map(|state| Action::Key {
            key: "End".into(),
            state,
        })
        .to_vec();
    actions.push(Action::Text {
        text: " beta".into(),
        route: waldo_protocol::TextRoutePreference::VirtualKeyboard,
    });
    let typed = act_verified(&mut client, &ready, actions).await;
    assert_eq!(
        typed.completion_evidence.frame_state,
        waldo_protocol::ApplicationFrameState::Settled,
        "{:?}",
        typed.completion_evidence
    );
    assert!(!typed.completion_evidence.settle_deadline_reached);
    assert_eq!(typed.verification, [true]);
    assert_eq!(typed.application_outcome, ApplicationOutcome::Completed);

    // End alone changed the frame, by taking away the selection the field
    // opened with, so on a busy machine the Act can settle before the
    // application draws the text. What follows cites a frame that shows it.
    let shown = observe_text_of_length(&mut client, &desktop, "alpha beta".len()).await;

    // The caret is at the end already, so End moves nothing, and GTK only
    // starts the caret's blink again.
    let nothing = act_verified(
        &mut client,
        &shown,
        [InputState::Pressed, InputState::Released]
            .map(|state| Action::Key {
                key: "End".into(),
                state,
            })
            .to_vec(),
    )
    .await;
    assert_application_unchanged(&nothing);
    assert_eq!(nothing.verification, [false]);
    assert_eq!(nothing.application_outcome, ApplicationOutcome::Failed);

    // The pointer is put out of the way first, and moved within the empty
    // corner once the caret is seen to blink, which leaves the application
    // as it was: the Act's samples differ only as the caret does.
    let output = desktop.outputs[0].logical_bounds;
    let corner = |inset: f64| Action::PointerMoveAbsolute {
        position: LogicalPoint {
            x: output.origin.x + output.width - inset,
            y: output.origin.y + output.height - inset,
        },
    };
    act(
        &mut client,
        &nothing.observation.expect("the Act observed its result"),
        vec![corner(8.0)],
    )
    .await;
    let still_pointer = observe(&mut client, &desktop).await;
    let blinking = tokio::time::timeout(FIXTURE_DEADLINE, async {
        loop {
            let later = observe(&mut client, &desktop).await;
            if later.image != still_pointer.image {
                break later;
            }
        }
    })
    .await
    .expect("the caret blinks");
    let still = act_verified(&mut client, &blinking, vec![corner(4.0)]).await;
    assert_application_unchanged(&still);
    assert_eq!(still.verification, [false]);
    assert_eq!(still.application_outcome, ApplicationOutcome::Failed);

    // An Act that a Stop reaches while it samples returns no observation,
    // though it has frames to show: the elements it would read for the last
    // of them were never read. A Stop can come before the first comparison
    // or after the last on a busy machine, and another is then sent.
    let released = request_patiently(
        &mut client,
        ClientMessage::Stop {
            request_id: RequestId::new(5),
            request: StopRequest {},
        },
    )
    .await;
    assert!(
        matches!(released, ServerMessage::Stopped { .. }),
        "{released:?}"
    );
    let driver = waldo_socket::PipelinedControllerClient::connect(
        &socket,
        ClientId::new("caret-blink-stop").unwrap(),
    )
    .await
    .unwrap();
    let mut before_stop = Duration::from_millis(400);
    let stopped = tokio::time::timeout(FIXTURE_DEADLINE, async {
        for corner in [8.0, 4.0].map(corner).iter().cycle() {
            let reply = driver.request(observe_output(&desktop, None)).await;
            let ServerMessage::Observed { observation, .. } = reply.unwrap() else {
                panic!("Observe failed");
            };
            let acting = driver
                .send(ClientMessage::Act {
                    request_id: RequestId::new(4),
                    request: ActRequest::new(observation.id, vec![corner.clone()]),
                })
                .await;
            tokio::time::sleep(before_stop).await;
            let reply = driver
                .request(ClientMessage::Stop {
                    request_id: RequestId::new(5),
                    request: StopRequest {},
                })
                .await
                .unwrap();
            assert!(matches!(reply, ServerMessage::Stopped { .. }), "{reply:?}");
            let reply = acting.response().await.unwrap();
            let ServerMessage::Acted { result, .. } = reply else {
                panic!("Act failed: {reply:?}");
            };
            if result.stop_reason != StopReason::Cancelled {
                before_stop = before_stop * 2 / 3;
            } else if result.completion_evidence.frames_compared < Some(2) {
                before_stop = before_stop * 3 / 2;
            } else {
                return result;
            }
        }
        unreachable!("the corners repeat")
    })
    .await
    .expect("a Stop reaches the Act while it samples");
    assert!(
        stopped.observation.is_none(),
        "the interrupted Act returned an observation"
    );
}

/// Observes until the frame itself shows field A of the text entry fixture
/// holding text of `length`, by the colour the fixture fills its key sink with.
async fn observe_text_of_length(
    client: &mut ControllerClient,
    desktop: &QueryResult,
    length: usize,
) -> Observation {
    let fill = Rgb([10 * length as u8, 0, 200]);
    tokio::time::timeout(FIXTURE_DEADLINE, async {
        loop {
            let frame = observe(client, desktop).await;
            let png = STANDARD.decode(&frame.image.data_base64).unwrap();
            let image = image::load_from_memory_with_format(&png, image::ImageFormat::Png)
                .unwrap()
                .into_rgb8();
            // The sink is far larger than this, and no other part is its colour.
            if image.pixels().filter(|pixel| **pixel == fill).count() > 1_000 {
                break frame;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("field A never showed text of length {length}"))
}

/// Asserts that an Act's samples saw no change to the application: GTK hides
/// the pointer while keys go in and shows it when it moves, so the pointer's
/// image alone may have changed.
#[track_caller]
fn assert_application_unchanged(result: &ActResult) {
    assert!(
        matches!(
            result.completion_evidence.frame_state,
            waldo_protocol::ApplicationFrameState::Unchanged
                | waldo_protocol::ApplicationFrameState::CursorOnly
        ),
        "{:?}",
        result.completion_evidence
    );
}

/// Acts on `before`, verifying that the frame changed from it, and returns
/// the result once every action has run.
async fn act_verified(
    client: &mut ControllerClient,
    before: &Observation,
    actions: Vec<Action>,
) -> ActResult {
    let action_count = actions.len();
    let reply = request_patiently(
        client,
        ClientMessage::Act {
            request_id: RequestId::new(4),
            request: ActRequest {
                verification: vec![Predicate::FrameChanged { from: before.id }],
                ..ActRequest::new(before.id, actions)
            },
        },
    )
    .await;
    let ServerMessage::Acted { result, .. } = reply else {
        panic!("Act failed: {reply:?}");
    };
    assert_eq!(result.receipts.len(), action_count, "{result:?}");
    for receipt in &result.receipts {
        assert_eq!(receipt.status, ReceiptStatus::Executed, "{receipt:?}");
    }
    result
}

#[tokio::test]
#[ignore = "requires Niri, Xvfb, AT-SPI, GTK 4 PyGObject and a systemd user manager"]
async fn a_read_receipt_names_the_type_read_and_a_refusal_its_code() {
    let root = TestDirectory::new("wdread");
    let ambient =
        PrivateDesktop::start(&DesktopSpec::in_directory(root.0.join("ambient"))).unwrap();
    let socket = root.0.join("controller.sock");
    let _daemon = Process(daemon_command(&socket, &ambient).spawn().unwrap());
    let mut client = connect_daemon(&socket, "clipboard-read").await;
    let desktop = query(&mut client, Some(DesktopSelector::Live {})).await;

    // GTK offers text under the charset type alone.
    let offered = "text/plain;charset=utf-8";
    let text = "Waldo read λ";
    let ready = root.0.join("gtk-offer-ready");
    let environment = ambient.launch_environment();
    let mut command = Command::new("python3");
    command
        .args([
            "-c",
            include_str!("../../waldo-clipboard/tests/fixtures/gtk_offer.py"),
        ])
        .arg(&ready)
        .args([offered, text]);
    for name in environment.unset {
        command.env_remove(name);
    }
    command.envs(environment.set).env("GDK_BACKEND", "wayland");
    let _owner = Process(command.spawn().unwrap());
    eventually("the GTK clipboard offer", || ready.exists().then_some(())).await;

    let before = observe(&mut client, &desktop).await;
    let read = act(
        &mut client,
        &before,
        vec![Action::ClipboardRead {
            mime_type: "text/plain".into(),
        }],
    )
    .await;
    assert_eq!(
        read.receipts[0].output,
        Some(ActionOutput::Clipboard {
            mime_type: offered.into(),
            data_base64: STANDARD.encode(text),
            text: Some(text.into()),
        })
    );

    let observation = observe(&mut client, &desktop).await;
    let reply = request(
        &mut client,
        ClientMessage::Act {
            request_id: RequestId::new(5),
            request: ActRequest::new(
                observation.id,
                vec![Action::ClipboardRead {
                    mime_type: "text/html".into(),
                }],
            ),
        },
    )
    .await;
    let ServerMessage::Acted { result, .. } = reply else {
        panic!("the refused read still answers the Act: {reply:?}");
    };
    let receipt = &result.receipts[0];
    assert_eq!(receipt.status, ReceiptStatus::Failed, "{receipt:?}");
    assert_eq!(receipt.output, None);
    let error = receipt.error.as_ref().unwrap();
    assert_eq!(error.code, ErrorCode::BackendFailure, "{error:?}");
    assert!(error.retryable, "{error:?}");
    assert_eq!(
        error.message,
        r#"the clipboard does not offer "text/html"; it offers "text/plain;charset=utf-8""#
    );
}

#[tokio::test]
#[ignore = "requires Niri, Xvfb, AT-SPI, GTK 4 PyGObject and a systemd user manager"]
async fn text_entry_finds_the_focus_input_gave_without_observing_it() {
    let root = TestDirectory::new("wdtext");
    let ambient =
        PrivateDesktop::start(&DesktopSpec::in_directory(root.0.join("ambient"))).unwrap();
    let socket = root.0.join("controller.sock");
    let _daemon = Process(daemon_command(&socket, &ambient).spawn().unwrap());
    let mut client = connect_daemon(&socket, "text-entry").await;
    let desktop = query(&mut client, Some(DesktopSelector::Live {})).await;

    let record = root.record("text-entry.json");
    let environment = ambient.launch_environment();
    let mut command = Command::new("python3");
    command
        .arg(
            Path::new("tests/fixtures/text_entry.py")
                .canonicalize()
                .unwrap(),
        )
        .arg(&record);
    for name in environment.unset {
        command.env_remove(name);
    }
    command.envs(environment.set).env("GTK_A11Y", "atspi");
    let mut app = Process(command.spawn().unwrap());
    let probe = test_probe(&root, "Waldo text entry probe");
    wait_for_window(&mut client, &desktop, &probe, &mut app).await;
    let recorded = || -> serde_json::Value {
        serde_json::from_str(&fs::read_to_string(&record).unwrap_or_default()).unwrap_or_default()
    };
    // Field A has focus in the last observation that reads accessibility.
    let deadline = Instant::now() + FIXTURE_DEADLINE;
    let ready = loop {
        let frame = observe(&mut client, &desktop).await;
        if frame.accessibility.iter().any(|node| {
            node.name.as_deref() == Some("Waldo field A")
                && node.states.iter().any(|state| state == "focused")
        }) && recorded()["a"] == "alpha"
        {
            break frame;
        }
        assert!(app.0.try_wait().unwrap().is_none());
        assert!(
            Instant::now() < deadline,
            "field A never had focus: {:?}",
            frame.accessibility_limitation
        );
        tokio::time::sleep(Duration::from_millis(30)).await;
    };
    let press = |key: &str| {
        [InputState::Pressed, InputState::Released].map(|state| Action::Key {
            key: key.into(),
            state,
        })
    };

    // Text goes to an element that takes none, as the key sink is, only
    // where the batch waited for that element to have the focus.
    let handle = |what: &str, is_it: fn(&AccessibilityNode) -> bool| {
        let found = ready.accessibility.iter().find(|node| is_it(node));
        let node = found.unwrap_or_else(|| panic!("no {what} in {:?}", ready.accessibility));
        node.handle.clone()
    };
    let field_b = handle("field B", |node| {
        node.name.as_deref() == Some("Waldo field B")
    });
    // GTK publishes no name for a drawing area, only that it takes focus.
    let sink = handle("key sink", |node| {
        node.name.is_none() && node.states.iter().any(|state| state == "focusable")
    });
    let wait_for_focus = |element: &waldo_protocol::ElementHandle| Action::Wait {
        predicate: Predicate::ElementState {
            element: element.clone(),
            state: "focused".into(),
            present: true,
        },
        timeout_ms: MAX_ACTION_DURATION_MS,
    };
    // Text that is to go by the accessibility route is the first action of
    // its batch, sent once the application has recorded the caret or the
    // selection that the keys before it made.
    let selected = async |start: usize, end: usize| {
        eventually("the caret or selection the keys gave field B", || {
            (recorded()["b_selection"] == serde_json::json!([start, end])).then_some(())
        })
        .await;
    };

    // Tab moves focus to field B, which no observation has seen focused,
    // and the text lands there and nowhere else.
    let mut actions = press("Tab").to_vec();
    actions.push(Action::Text {
        text: "Waldo 42!".into(),
        route: waldo_protocol::TextRoutePreference::Automatic,
    });
    actions.extend(press("Return"));
    let entered = act(&mut client, &ready, actions).await;
    assert_eq!(
        entered.receipts[2].route,
        Some(waldo_protocol::ActionRoute::VirtualKeyboard),
        "{:?}",
        entered.receipts[2]
    );
    let after = eventually("field B activated", || {
        let after = recorded();
        (after["activated"] == "Waldo 42!").then_some(after)
    })
    .await;
    assert_eq!(after["a"], "alpha");
    assert_eq!(after["b"], "Waldo 42!");

    // A paste into that field is read back there.
    let chord = |keys: [&str; 2]| Action::KeyChord {
        keys: keys.map(str::to_owned).to_vec(),
    };
    let all = act(
        &mut client,
        &entered.observation.unwrap(),
        vec![chord(["ctrl", "a"])],
    )
    .await;
    selected(0, "Waldo 42!".len()).await;
    let pasted = act(
        &mut client,
        &all.observation.unwrap(),
        vec![Action::Text {
            text: "paste-λ".into(),
            route: waldo_protocol::TextRoutePreference::ClipboardPaste,
        }],
    )
    .await;
    assert_eq!(recorded()["b"], "paste-λ");

    // Text for an element that gives no text to read back is typed, not
    // pasted.
    let mut actions = press("Tab").to_vec();
    actions.push(wait_for_focus(&sink));
    actions.push(Action::Text {
        text: "typed".into(),
        route: waldo_protocol::TextRoutePreference::Automatic,
    });
    let typed = act(&mut client, &pasted.observation.unwrap(), actions).await;
    assert_eq!(
        typed.receipts[3].route,
        Some(waldo_protocol::ActionRoute::VirtualKeyboard),
        "{:?}",
        typed.receipts[3]
    );
    eventually("the key sink's typing", || {
        (recorded()["typed"] == "typed").then_some(())
    })
    .await;
    assert_eq!(recorded()["b"], "paste-λ");

    // Text entered into a field that holds text goes in at the caret, and
    // the next entry follows it, by the semantic route as by the others.
    let text = |text: &str| Action::Text {
        text: text.into(),
        route: waldo_protocol::TextRoutePreference::Automatic,
    };
    let mut actions = vec![chord(["shift", "Tab"]), wait_for_focus(&field_b)];
    actions.extend(press("End"));
    let ended = act(&mut client, &typed.observation.unwrap(), actions).await;
    selected(7, 7).await;
    let appended = act(
        &mut client,
        &ended.observation.unwrap(),
        vec![text(" end"), text("!")],
    )
    .await;
    for receipt in &appended.receipts {
        assert_eq!(
            receipt.route,
            Some(waldo_protocol::ActionRoute::Accessibility),
            "{receipt:?}"
        );
    }
    eventually("text appended to field B", || {
        (recorded()["b"] == "paste-λ end!").then_some(())
    })
    .await;

    // In place of a selection, it replaces the selection and nothing else.
    // Text beyond ASCII, which the semantic route does not take, is pasted
    // at the caret the entry before it left.
    let mut actions = press("Home").to_vec();
    actions.extend((0.."paste".len()).map(|_| chord(["shift", "Right"])));
    let selecting = act(&mut client, &appended.observation.unwrap(), actions).await;
    selected(0, "paste".len()).await;
    let replaced = act(
        &mut client,
        &selecting.observation.unwrap(),
        vec![text("copy"), text("λ")],
    )
    .await;
    let routes: Vec<_> = replaced
        .receipts
        .iter()
        .map(|receipt| receipt.route)
        .collect();
    assert_eq!(
        routes,
        [
            Some(waldo_protocol::ActionRoute::Accessibility),
            Some(waldo_protocol::ActionRoute::ClipboardPaste)
        ],
        "{:?}",
        replaced.receipts
    );
    eventually("the selection in field B replaced", || {
        (recorded()["b"] == "copyλ-λ end!").then_some(())
    })
    .await;

    // Asked for by name, the semantic route refuses that text, and nothing
    // is entered.
    let named = |text: &str| Action::Text {
        text: text.into(),
        route: waldo_protocol::TextRoutePreference::Accessibility,
    };
    selected(5, 5).await;
    let before = replaced.observation.unwrap();
    let error = refused(&mut client, &before, named("λ")).await;
    assert_eq!(error.code, ErrorCode::UnsupportedCapability, "{error:?}");

    // At a caret inside the text, and over a selection with text on both
    // sides, it takes the rest and leaves what is beside them alone.
    let inserted = act(&mut client, &before, vec![named("in")]).await;
    eventually("text at the caret inside field B", || {
        (recorded()["b"] == "copyλin-λ end!").then_some(())
    })
    .await;
    let selecting = act(
        &mut client,
        &inserted.observation.unwrap(),
        vec![chord(["shift", "Right"])],
    )
    .await;
    selected(7, 8).await;
    act(
        &mut client,
        &selecting.observation.unwrap(),
        vec![named("+")],
    )
    .await;
    eventually("the selection inside field B replaced", || {
        (recorded()["b"] == "copyλin+λ end!").then_some(())
    })
    .await;
    assert_eq!(recorded()["a"], "alpha");
}

/// Text longer than an observation reads whole, and than the compositor's
/// connection takes at once: pasted over all a field holds and into the middle
/// of a field already too long to read whole, and typed.
#[tokio::test]
#[ignore = "requires Niri, Xvfb, AT-SPI, GTK 4 PyGObject and a systemd user manager"]
async fn long_text_goes_in_whole_and_its_receipt_says_so() {
    let root = TestDirectory::new("wdlong");
    let ambient =
        PrivateDesktop::start(&DesktopSpec::in_directory(root.0.join("ambient"))).unwrap();
    let socket = root.0.join("controller.sock");
    let _daemon = Process(daemon_command(&socket, &ambient).spawn().unwrap());
    let mut client = connect_daemon(&socket, "long-text").await;
    let desktop = query(&mut client, Some(DesktopSelector::Live {})).await;
    let record = root.record("text-entry.json");
    let _app = launch_text_entry(&ambient, &record);
    let (mut frame, ..) = observe_field_b(&mut client, &desktop, None, None).await;

    let numbered = |line: &str, count: usize| -> String {
        (0..count)
            .map(|number| format!("{line} {number:04}. "))
            .collect()
    };
    let typed = numbered("typed", 340);
    let pasted = numbered("naïve – pasté", 50);
    let longest = numbered("naïve – pasté", 1000);
    let within = numbered("within", 50);
    assert!(typed.len() > 4000 && longest.chars().count() >= 20_000);
    let enter = |text: &str, route| Action::Text {
        text: text.into(),
        route,
    };
    let chord = |keys: &[&str]| Action::KeyChord {
        keys: keys.iter().map(|&key| key.into()).collect(),
    };

    // Field A has the focus as the window opens. GTK takes many seconds over
    // each key in an entry of thousands of characters, so the paste that
    // moves the caret first comes while the field is shorter. Its text is
    // already selected then, so Home gives ctrl+a something to change, which
    // text behind it waits to see.
    let steps = [
        (
            vec![
                chord(&["Home"]),
                chord(&["ctrl", "a"]),
                enter(&pasted, waldo_protocol::TextRoutePreference::ClipboardPaste),
            ],
            pasted.clone(),
        ),
        (
            vec![
                chord(&["Home"]),
                chord(&["Right"]),
                enter(&within, waldo_protocol::TextRoutePreference::ClipboardPaste),
            ],
            format!("n{within}{}", &pasted[1..]),
        ),
        (
            vec![
                chord(&["ctrl", "a"]),
                enter(&typed, waldo_protocol::TextRoutePreference::VirtualKeyboard),
            ],
            typed.clone(),
        ),
        (
            vec![
                chord(&["ctrl", "a"]),
                enter(
                    &longest,
                    waldo_protocol::TextRoutePreference::ClipboardPaste,
                ),
            ],
            longest.clone(),
        ),
    ];
    for (actions, expected) in steps {
        let count = actions.len();
        let result = send_act(&mut client, &frame, actions).await;
        assert_executed(&result, count);
        eventually("the field to hold the whole text", || {
            (recorded_fields(&record)["a"] == expected.as_str()).then_some(())
        })
        .await;
        frame = observe_elements(&mut client, &desktop, None).await;
    }
}

/// An application that stands still for some seconds as long text is typed
/// into it, as a busy one does, is still connected when it goes on, and takes
/// in the whole text.
#[tokio::test]
#[ignore = "requires Niri, Xvfb, AT-SPI, GTK 4 PyGObject and a systemd user manager"]
async fn an_application_that_stands_still_as_text_is_typed_gets_it_all() {
    let root = TestDirectory::new("wdfroze");
    let ambient =
        PrivateDesktop::start(&DesktopSpec::in_directory(root.0.join("ambient"))).unwrap();
    let socket = root.0.join("controller.sock");
    let _daemon = Process(daemon_command(&socket, &ambient).spawn().unwrap());
    let mut client = connect_daemon(&socket, "frozen-window").await;
    let desktop = query(&mut client, Some(DesktopSelector::Live {})).await;
    let record = root.record("text-entry.json");
    let app = launch_text_entry(&ambient, &record);
    let (frame, ..) = observe_field_b(&mut client, &desktop, None, None).await;
    // The key sink, two Tabs on, takes keys in faster than a field does.
    let tab = pressed(&["Tab"]);
    let result = send_act(&mut client, &frame, vec![tab.clone(), tab]).await;
    assert_executed(&result, 2);

    // Sent as fast as the compositor takes it, all of this would be waiting
    // for the application long before it went on.
    let text = "0123456789".repeat(3_000);
    let arrived = || {
        let recorded = recorded_fields(&record);
        recorded["typed"].as_str().unwrap_or("").to_owned()
    };
    let standstill = async {
        eventually("the typing to begin", || {
            (!arrived().is_empty()).then_some(())
        })
        .await;
        let stopped = Stopped::stop(&app);
        tokio::time::sleep(Duration::from_secs(3)).await;
        drop(stopped);
    };
    let long_text = typed(&text, waldo_protocol::TextRoutePreference::VirtualKeyboard);
    let typing = send_act(&mut client, &frame, vec![long_text]);
    let (result, ()) = tokio::join!(typing, standstill);
    assert_executed(&result, 1);
    eventually("the whole text to arrive", || {
        (arrived().len() >= text.len()).then_some(())
    })
    .await;
    assert!(arrived() == text, "the text arrived changed");
}

/// What a person does to the windows of their desktop as an agent types.
#[derive(Clone, Copy, Debug)]
enum Turn {
    /// Turns to another window.
    Away,
    /// Closes the window being typed into.
    Closes,
    /// Opens another window.
    Opens,
}

/// Long text is typed no further once its window loses the focus: where a
/// person turns to another, closes it or opens one over it. At most the last
/// few characters reach the window that has the focus then, and the receipt
/// says how many were sent and how many of those may have.
#[tokio::test]
#[ignore = "requires Niri, Xvfb, AT-SPI, GTK 4 PyGObject and a systemd user manager"]
async fn typing_stops_where_its_window_loses_the_focus() {
    let root = TestDirectory::new("wdturn");
    let ambient =
        PrivateDesktop::start(&DesktopSpec::in_directory(root.0.join("ambient"))).unwrap();
    let socket = root.0.join("controller.sock");
    let _daemon = Process(daemon_command(&socket, &ambient).spawn().unwrap());
    let mut client = connect_daemon(&socket, "turning-away").await;
    let desktop = query(&mut client, Some(DesktopSelector::Live {})).await;
    let niri = ambient.endpoints().niri_socket().unwrap().to_owned();
    let digits = |record: &Path| {
        let recorded = recorded_fields(record);
        ["a", "typed"]
            .iter()
            .flat_map(|part| recorded[part].as_str().unwrap_or("").chars())
            .filter(char::is_ascii_digit)
            .count()
    };
    let text = "0123456789".repeat(6_000);

    for turn in [Turn::Away, Turn::Closes, Turn::Opens] {
        let named = |name: &str| root.record(&format!("{turn:?}-{name}"));
        let (other_record, typed_record) = (named("other.json"), named("typed.json"));
        let opens = named("opens");
        let _other = launch_gtk(
            &ambient,
            "text_entry.py",
            &[other_record.as_os_str(), opens.as_os_str()],
        );
        eventually("the other window to be ready", || {
            other_record.with_extension("ready").exists().then_some(())
        })
        .await;
        let mut other_id = None;
        if !matches!(turn, Turn::Opens) {
            fs::write(&opens, "").unwrap();
            other_id = Some(observe_field_b(&mut client, &desktop, None, None).await.1);
        }
        let typed_in = launch_text_entry(&ambient, &typed_record);
        let (frame, ..) = observe_field_b(&mut client, &desktop, None, other_id.as_ref()).await;

        let person = async {
            eventually("the typing to begin", || {
                (digits(&typed_record) > 0).then_some(())
            })
            .await;
            match turn {
                Turn::Away => {
                    let id = &other_id.as_ref().unwrap().0;
                    let mut niri = std::os::unix::net::UnixStream::connect(&niri).unwrap();
                    writeln!(niri, r#"{{"Action":{{"FocusWindow":{{"id":{id}}}}}}}"#).unwrap();
                    let mut reply = String::new();
                    std::io::BufRead::read_line(&mut std::io::BufReader::new(niri), &mut reply)
                        .unwrap();
                    assert!(reply.contains("Handled"), "{reply}");
                    Some(typed_in)
                }
                Turn::Closes => {
                    drop(typed_in);
                    None
                }
                Turn::Opens => {
                    fs::write(&opens, "").unwrap();
                    Some(typed_in)
                }
            }
        };
        // The key sink, two Tabs on, takes keys in faster than a field does.
        // It is no text field, so text goes there in an Act of its own.
        let tab = Action::KeyChord {
            keys: vec!["Tab".into()],
        };
        let long_text = Action::Text {
            text: text.clone(),
            route: waldo_protocol::TextRoutePreference::VirtualKeyboard,
        };
        let result = send_act(&mut client, &frame, vec![tab.clone(), tab]).await;
        assert_executed(&result, 2);
        let typing = send_act(&mut client, &frame, vec![long_text]);
        let (result, typed_in) = tokio::join!(typing, person);

        let receipt = &result.receipts[0];
        assert_eq!(
            receipt.status,
            ReceiptStatus::Indeterminate,
            "{turn:?}: {receipt:?}"
        );
        let error = receipt.error.as_ref().unwrap();
        assert_eq!(error.code, ErrorCode::FocusChanged, "{turn:?}: {error:?}");
        assert!(!error.retryable, "{error:?}");
        let numbers: Vec<usize> = error
            .message
            .split(|character: char| !character.is_ascii_digit())
            .filter_map(|number| number.parse().ok())
            .collect();
        let [sent, total, doubtful] = numbers[..] else {
            panic!("the receipt says how much was sent: {error:?}");
        };
        assert!(total == text.len() && sent < total, "{turn:?}: {error:?}");
        if typed_in.is_some() {
            // Every character sent is in one window or the other.
            eventually("both windows to hold what was sent", || {
                (digits(&typed_record) + digits(&other_record) == sent).then_some(())
            })
            .await;
        }
        // No more than one burst, which is eight digits, is ever in doubt.
        let strayed = digits(&other_record);
        assert!(
            strayed <= doubtful && doubtful <= 8,
            "{turn:?}: {strayed} strayed: {error:?}"
        );
    }
}

/// Keeps a process stopped with SIGSTOP, as a hung application is, and
/// lets it go on when dropped.
struct Stopped(nix::unistd::Pid);

impl Stopped {
    fn stop(process: &Process) -> Self {
        let pid = nix::unistd::Pid::from_raw(process.0.id() as i32);
        nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGSTOP).unwrap();
        Self(pid)
    }
}

impl Drop for Stopped {
    fn drop(&mut self) {
        let _ = nix::sys::signal::kill(self.0, nix::sys::signal::Signal::SIGCONT);
    }
}

/// How long a request against a stopped application may take: well short
/// of the 300 seconds the accessibility bus itself waits for a reply.
const HUNG_APPLICATION_DEADLINE: Duration = Duration::from_secs(60);

/// Opens a window of two labelled fields that keeps what they hold in
/// `record`.
fn launch_text_entry(ambient: &PrivateDesktop, record: &Path) -> Process {
    launch_gtk(ambient, "text_entry.py", &[record.as_os_str()])
}

/// Opens the GTK 4 window that `fixture` draws, given `arguments`.
fn launch_gtk(ambient: &PrivateDesktop, fixture: &str, arguments: &[&OsStr]) -> Process {
    let environment = ambient.launch_environment();
    let mut command = Command::new("python3");
    command
        .arg(
            Path::new("tests/fixtures")
                .join(fixture)
                .canonicalize()
                .unwrap(),
        )
        .args(arguments);
    for name in environment.unset {
        command.env_remove(name);
    }
    command.envs(environment.set).env("GTK_A11Y", "atspi");
    Process(command.spawn().unwrap())
}

/// The login form that handles each key and button late, and in order,
/// answering questions about its elements at once meanwhile. It is alone on a
/// desktop, as an agent first sees it: the empty name field has the focus. The daemon and the application go before
/// the desktop they are on, and that before its directory.
struct SlowForm {
    client: ControllerClient,
    desktop: QueryResult,
    ready: Observation,
    record: PathBuf,
    _app: Process,
    _daemon: Process,
    _ambient: PrivateDesktop,
    _root: TestDirectory,
}

impl SlowForm {
    async fn open(test: &str, delay: Duration) -> Self {
        let root = TestDirectory::new(test);
        let ambient =
            PrivateDesktop::start(&DesktopSpec::in_directory(root.0.join("ambient"))).unwrap();
        let socket = root.0.join("controller.sock");
        let daemon = Process(daemon_command(&socket, &ambient).spawn().unwrap());
        let mut client = connect_daemon(&socket, test).await;
        let desktop = query(&mut client, Some(DesktopSelector::Live {})).await;
        let record = root.record("slow-form.json");
        let delay = delay.as_millis().to_string();
        let mut app = launch_gtk(
            &ambient,
            "slow_form.py",
            &[record.as_os_str(), OsStr::new(&delay)],
        );
        let probe = test_probe(&root, "Waldo slow form");
        wait_for_window(&mut client, &desktop, &probe, &mut app).await;
        let deadline = Instant::now() + FIXTURE_DEADLINE;
        let ready = loop {
            let frame = observe(&mut client, &desktop).await;
            if frame.focus.element.is_some() {
                break frame;
            }
            assert!(Instant::now() < deadline, "the form never had focus");
            tokio::time::sleep(Duration::from_millis(30)).await;
        };
        Self {
            client,
            desktop,
            ready,
            record,
            _app: app,
            _daemon: daemon,
            _ambient: ambient,
            _root: root,
        }
    }

    /// Checks that the last of `actions`, a text, was refused, that the form
    /// was sent the `events` events of the actions before it and no more, and
    /// that no field holds anything once it handled the first of those.
    async fn refuses_the_last(mut self, actions: Vec<Action>, events: u64, codes: &[ErrorCode]) {
        let last = actions.len() - 1;
        let result = send_act(&mut self.client, &self.ready, actions).await;
        let receipt = &result.receipts[last];
        assert_eq!(receipt.status, ReceiptStatus::Failed, "{result:?}");
        let error = receipt.error.as_ref().unwrap();
        assert!(codes.contains(&error.code), "{error:?}");
        let after = eventually("the form to handle its input", || {
            let recorded = recorded_fields(&self.record);
            (recorded["handled"].as_u64() >= Some(2)).then_some(recorded)
        })
        .await;
        assert_eq!(after["arrived"], events, "{after}");
        for field in ["name", "password", "note"] {
            assert_eq!(after[field], "", "{after}");
        }
    }
}

fn typed(text: &str, route: waldo_protocol::TextRoutePreference) -> Action {
    Action::Text {
        text: text.into(),
        route,
    }
}

fn pressed(keys: &[&str]) -> Action {
    Action::KeyChord {
        keys: keys.iter().map(|key| (*key).to_owned()).collect(),
    }
}

/// A click in the slow form, whose window fills its output, this far down it.
fn clicked(y: f64) -> Action {
    Action::PointerClick {
        position: LogicalPoint { x: 300.0, y },
        button: PointerButton::Primary,
        count: 1,
    }
}

const NAME_FIELD: f64 = 65.0;
const OPEN_BUTTON: f64 = 185.0;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Niri, Xvfb, AT-SPI, GTK 4 PyGObject and a systemd user manager"]
async fn a_login_filled_in_by_one_act_reaches_its_fields_however_late_they_take_the_focus() {
    let automatic = waldo_protocol::TextRoutePreference::Automatic;
    // Neither field has anything for the keys to select.
    for select_all in [&[][..], &[pressed(&["ctrl", "a"])]] {
        let mut form = SlowForm::open("wdlogin", Duration::from_millis(100)).await;
        let actions = [
            &[clicked(NAME_FIELD)],
            select_all,
            &[typed("alice", automatic), pressed(&["Tab"])],
            select_all,
            &[typed("secret", automatic), pressed(&["Return"])],
        ]
        .concat();
        act(&mut form.client, &form.ready, actions).await;
        let after = eventually("the form submitted", || {
            let recorded = recorded_fields(&form.record);
            (recorded["submitted"] == 1).then_some(recorded)
        })
        .await;
        assert_eq!(after["name"], "alice", "{after}");
        assert_eq!(after["password"], "secret", "{after}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Niri, Xvfb, AT-SPI, GTK 4 PyGObject and a systemd user manager"]
async fn text_sent_after_a_late_tab_never_enters_the_field_being_left() {
    use waldo_protocol::TextRoutePreference::{Accessibility, ClipboardPaste, VirtualKeyboard};
    let delay = Duration::from_millis(300);
    for (route, taken) in [
        (
            VirtualKeyboard,
            waldo_protocol::ActionRoute::VirtualKeyboard,
        ),
        (ClipboardPaste, waldo_protocol::ActionRoute::ClipboardPaste),
    ] {
        let mut form = SlowForm::open("wdtab", delay).await;
        let actions = vec![pressed(&["Tab"]), typed("secret", route)];
        // A password field gives no text to confirm a paste by.
        let result = send_act(&mut form.client, &form.ready, actions).await;
        assert_ne!(result.receipts[1].status, ReceiptStatus::Failed);
        assert_eq!(result.receipts[1].route, Some(taken));
        let after = eventually("the password entered", || {
            let recorded = recorded_fields(&form.record);
            (recorded["password"] == "secret").then_some(recorded)
        })
        .await;
        assert_eq!(after["name"], "", "{after}");
    }
    // This route would reach the application ahead of the Tab.
    let form = SlowForm::open("wdtab", delay).await;
    let actions = vec![pressed(&["Tab"]), typed("secret", Accessibility)];
    form.refuses_the_last(actions, 2, &[ErrorCode::UnsupportedCapability])
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Niri, Xvfb, AT-SPI, GTK 4 PyGObject and a systemd user manager"]
async fn text_is_refused_while_the_input_before_it_may_yet_open_a_window() {
    use waldo_protocol::TextRoutePreference::{Automatic, ClipboardPaste, VirtualKeyboard};
    // The window opens while the text waits, or long after it was refused.
    let soon = (Duration::from_millis(300), ErrorCode::FocusChanged);
    let late = (Duration::from_secs(4), ErrorCode::WaitFailed);
    for (input, events, route, (delay, code)) in [
        (clicked(OPEN_BUTTON), 2, Automatic, soon),
        (pressed(&["ctrl", "n"]), 4, VirtualKeyboard, late),
        (pressed(&["ctrl", "n"]), 4, ClipboardPaste, soon),
    ] {
        let form = SlowForm::open("wdopen", delay).await;
        form.refuses_the_last(vec![input, typed("note", route)], events, &[code])
            .await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Niri, Xvfb, AT-SPI, GTK 4 PyGObject and a systemd user manager"]
async fn a_click_in_the_field_that_has_the_focus_takes_text_in_a_window_niri_does_not_place() {
    let automatic = waldo_protocol::TextRoutePreference::Automatic;
    let mut form = SlowForm::open("wdtiled", Duration::from_millis(100)).await;
    let window_id = form.ready.focus.window_id.clone().unwrap();
    let narrow = Action::Window {
        window_id,
        operation: WindowOperation::SetSize {
            width: 800,
            height: 700,
        },
    };
    act(&mut form.client, &form.ready, vec![narrow]).await;
    let ready = observe(&mut form.client, &form.desktop).await;
    let window = &query(&mut form.client, Some(DesktopSelector::Live {}))
        .await
        .windows[0];
    let size = window.logical_size.unwrap();
    assert_eq!((size.width, size.height), (800.0, 700.0));
    assert_eq!(window.logical_bounds, None);

    // The field is empty, then holds text with the caret already at its end.
    // A drag over the empty part of the form shows nothing either.
    let drag = Action::PointerDrag {
        from: LogicalPoint { x: 300.0, y: 400.0 },
        to: LogicalPoint { x: 340.0, y: 420.0 },
        button: PointerButton::Primary,
        duration_ms: 100,
    };
    for actions in [
        vec![clicked(NAME_FIELD), typed("al", automatic)],
        vec![clicked(NAME_FIELD), typed("ic", automatic)],
        vec![drag, clicked(NAME_FIELD), typed("e", automatic)],
    ] {
        act(&mut form.client, &ready, actions).await;
    }
    let after = eventually("the text in the field", || {
        let recorded = recorded_fields(&form.record);
        (recorded["name"] == "alice").then_some(recorded)
    })
    .await;
    assert_eq!(after["password"], "", "{after}");
}

/// What the fields of the window opened with `record` hold.
fn recorded_fields(record: &Path) -> serde_json::Value {
    serde_json::from_str(&fs::read_to_string(record).unwrap_or_default()).unwrap_or_default()
}

/// An observation that reads field B, the window the field is in and its
/// handle, once it is read in a window that is not `other`. It reads the
/// elements of the window `named`, or of the focused one.
async fn observe_field_b(
    client: &mut ControllerClient,
    desktop: &QueryResult,
    named: Option<&WindowId>,
    other: Option<&WindowId>,
) -> (Observation, WindowId, ElementHandle) {
    let deadline = Instant::now() + FIXTURE_DEADLINE;
    loop {
        let frame = observe_elements(client, desktop, named).await;
        let field = frame
            .accessibility
            .iter()
            .find(|node| {
                node.name.as_deref() == Some("Waldo field B")
                    && node.window_id.is_some()
                    && node.window_id.as_ref() != other
            })
            .map(|node| (node.window_id.clone().unwrap(), node.handle.clone()));
        if let Some((window, field)) = field {
            break (frame, window, field);
        }
        assert!(
            Instant::now() < deadline,
            "field B was never observed in the window awaited: {:?}",
            frame.accessibility_limitation
        );
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
}

fn set_text(element: &ElementHandle, text: &str) -> Action {
    Action::Accessibility {
        element: element.clone(),
        operation: AccessibilityOperation::SetText { text: text.into() },
    }
}

/// Sends one action that is to be refused before anything is sent, and
/// gives the error of its receipt.
async fn refused(
    client: &mut ControllerClient,
    before: &Observation,
    action: Action,
) -> waldo_protocol::ProtocolError {
    let reply = request(
        client,
        ClientMessage::Act {
            request_id: RequestId::new(20),
            request: ActRequest::new(before.id, vec![action]),
        },
    )
    .await;
    let ServerMessage::Acted { result, .. } = reply else {
        panic!("Act failed: {reply:?}");
    };
    let receipt = &result.receipts[0];
    assert_eq!(
        (receipt.status, receipt.route),
        (ReceiptStatus::Failed, None),
        "{receipt:?}"
    );
    receipt.error.clone().unwrap()
}

#[tokio::test]
#[ignore = "requires Niri, Xvfb, AT-SPI, GTK 4 PyGObject and a systemd user manager"]
async fn an_accessibility_action_reaches_only_the_window_its_observation_had_focused() {
    let root = TestDirectory::new("wdwindow");
    let ambient =
        PrivateDesktop::start(&DesktopSpec::in_directory(root.0.join("ambient"))).unwrap();
    let socket = root.0.join("controller.sock");
    let _daemon = Process(daemon_command(&socket, &ambient).spawn().unwrap());
    let mut client = connect_daemon(&socket, "grounded-window").await;
    let desktop = query(&mut client, Some(DesktopSelector::Live {})).await;

    let first_record = root.record("first.json");
    let mut first = launch_text_entry(&ambient, &first_record);
    let probe = test_probe(&root, "Waldo text entry probe");
    wait_for_window(&mut client, &desktop, &probe, &mut first).await;
    let (_, first_window, first_field) = observe_field_b(&mut client, &desktop, None, None).await;

    // A second window opens and takes focus.
    let second_record = root.record("second.json");
    let mut second = launch_text_entry(&ambient, &second_record);
    // An observation that names no window reads the focused one alone.
    let (focused_second, _, second_field) =
        observe_field_b(&mut client, &desktop, None, Some(&first_window)).await;
    assert!(first.0.try_wait().unwrap().is_none());
    assert!(second.0.try_wait().unwrap().is_none());

    // The handle kept from the first window's observation is refused in a
    // batch grounded on the second, and nothing reaches the first window.
    let error = refused(
        &mut client,
        &focused_second,
        set_text(&first_field, "behind"),
    )
    .await;
    assert_eq!(error.code, ErrorCode::StaleAccessibilityTarget, "{error:?}");
    assert!(
        error
            .message
            .contains(&format!("window {}", first_window.0)),
        "{error:?}"
    );

    // The same batch reaches the field of the window it is grounded on.
    act(
        &mut client,
        &focused_second,
        vec![set_text(&second_field, "here")],
    )
    .await;
    eventually("the second window's field B to hold the text", || {
        (recorded_fields(&second_record)["b"] == "here").then_some(())
    })
    .await;
    assert_eq!(
        recorded_fields(&first_record)["b"],
        "",
        "{}",
        recorded_fields(&first_record)
    );
}

#[tokio::test]
#[ignore = "requires Niri, Xvfb, AT-SPI, GTK 4 PyGObject and a systemd user manager"]
async fn an_element_action_reaches_a_window_beside_the_focused_one_and_leaves_focus_alone() {
    let root = TestDirectory::new("wdbeside");
    let ambient =
        PrivateDesktop::start(&DesktopSpec::in_directory(root.0.join("ambient"))).unwrap();
    let socket = root.0.join("controller.sock");
    let _daemon = Process(daemon_command(&socket, &ambient).spawn().unwrap());
    let mut client = connect_daemon(&socket, "beside-the-focus").await;
    let desktop = query(&mut client, Some(DesktopSelector::Live {})).await;

    let first_record = root.record("first.json");
    let mut first = launch_text_entry(&ambient, &first_record);
    let probe = test_probe(&root, "Waldo text entry probe");
    wait_for_window(&mut client, &desktop, &probe, &mut first).await;
    let (_, first_window, _) = observe_field_b(&mut client, &desktop, None, None).await;
    let second_record = root.record("second.json");
    let _second = launch_text_entry(&ambient, &second_record);
    let (opened, second_window, _) =
        observe_field_b(&mut client, &desktop, None, Some(&first_window)).await;

    // Both windows fit the output side by side, and the second has focus.
    // Focusing the first in passing scrolls it back into view.
    let window_action = |window: &WindowId, operation| Action::Window {
        window_id: window.clone(),
        operation,
    };
    let narrow = || WindowOperation::SetSize {
        width: 900,
        height: 1000,
    };
    act(
        &mut client,
        &opened,
        vec![
            window_action(&first_window, narrow()),
            window_action(&second_window, narrow()),
            window_action(&first_window, WindowOperation::Focus {}),
            window_action(&second_window, WindowOperation::Focus {}),
        ],
    )
    .await;

    // The named window's elements are read, and focus is told as it is.
    let (beside, window, first_field) =
        observe_field_b(&mut client, &desktop, Some(&first_window), None).await;
    assert_eq!(window, first_window);
    assert!(
        beside
            .accessibility
            .iter()
            .all(|node| node.window_id.as_ref() == Some(&first_window)),
        "{:?}",
        beside.accessibility
    );
    assert_eq!(beside.focus.window_id.as_ref(), Some(&second_window));
    assert_eq!(beside.focus.element, None);

    let button = beside
        .accessibility
        .iter()
        .find(|node| node.name.as_deref() == Some("Waldo button") && !node.actions.is_empty())
        .unwrap_or_else(|| panic!("the button offers no action: {:?}", beside.accessibility));
    let press_button = Action::Accessibility {
        element: button.handle.clone(),
        operation: AccessibilityOperation::Invoke {
            action: button.actions[0].clone(),
        },
    };

    // Text and two presses reach it in view, each press though the button
    // still shows the one before, and focus stays where it was.
    let reply = request(
        &mut client,
        ClientMessage::Act {
            request_id: RequestId::new(21),
            request: ActRequest {
                verification: vec![Predicate::FrameChanged { from: beside.id }],
                ..ActRequest::new(
                    beside.id,
                    vec![
                        set_text(&first_field, "beside"),
                        press_button.clone(),
                        press_button,
                    ],
                )
            },
        },
    )
    .await;
    let ServerMessage::Acted { result, .. } = reply else {
        panic!("Act failed: {reply:?}");
    };
    assert_eq!(result.receipts.len(), 3, "{result:?}");
    for receipt in &result.receipts {
        assert_eq!(receipt.status, ReceiptStatus::Executed, "{result:?}");
    }
    assert_eq!(result.verification, [true]);
    eventually("the text and the presses to reach the first window", || {
        let first = recorded_fields(&first_record);
        (first["b"] == "beside" && first["pressed"] == 2).then_some(())
    })
    .await;
    let second = recorded_fields(&second_record);
    assert_eq!((&second["b"], &second["pressed"]), (&"".into(), &0.into()));

    // The closing observation reads the same window again.
    let closing = result.observation.unwrap();
    assert_eq!(closing.focus.window_id.as_ref(), Some(&second_window));
    assert!(
        closing.accessibility.iter().any(|node| {
            node.handle == first_field && node.window_id.as_ref() == Some(&first_window)
        }),
        "{:?}",
        closing.accessibility_limitation
    );

    // An element is given focus only in the window that has it.
    let error = refused(
        &mut client,
        &closing,
        Action::Accessibility {
            element: first_field.clone(),
            operation: AccessibilityOperation::Focus {},
        },
    )
    .await;
    assert_eq!(error.code, ErrorCode::StaleAccessibilityTarget, "{error:?}");

    // Once the output no longer shows the window, it is left alone.
    let current = query(&mut client, Some(DesktopSelector::Live {})).await;
    assert_eq!(current.focused_window.as_ref(), Some(&second_window));
    let hidden = current
        .workspaces
        .iter()
        .find(|workspace| !workspace.active)
        .unwrap()
        .id;
    act(
        &mut client,
        &closing,
        vec![window_action(
            &first_window,
            WindowOperation::MoveToWorkspace {
                workspace_id: hidden,
            },
        )],
    )
    .await;
    let error = refused(&mut client, &closing, set_text(&first_field, "hidden")).await;
    assert_eq!(error.code, ErrorCode::TargetLost, "{error:?}");
    assert_eq!(recorded_fields(&first_record)["b"], "beside");
    let unread = observe_elements(&mut client, &desktop, Some(&first_window)).await;
    assert!(!unread.accessibility_available);
    assert!(
        unread
            .accessibility_limitation
            .as_deref()
            .is_some_and(|limitation| limitation.contains("is not on the workspace")),
        "{:?}",
        unread.accessibility_limitation
    );
}

#[tokio::test]
#[ignore = "requires Niri, Xvfb, AT-SPI, PySide6 and a systemd user manager"]
async fn a_qt_applications_elements_are_named_and_worked_in_the_window_they_were_read_in() {
    let root = TestDirectory::new("wdqt");
    let ambient =
        PrivateDesktop::start(&DesktopSpec::in_directory(root.0.join("ambient"))).unwrap();
    let socket = root.0.join("controller.sock");
    let _daemon = Process(daemon_command(&socket, &ambient).spawn().unwrap());
    let mut client = connect_daemon(&socket, "qt-elements").await;
    let desktop = query(&mut client, Some(DesktopSelector::Live {})).await;

    // One process has both windows, each with the same controls.
    let record = root.record("qt.json");
    let mut app = Process(qt_controls(&ambient, &record).spawn().unwrap());
    for name in ["Waldo Qt window one", "Waldo Qt window two"] {
        wait_for_window(&mut client, &desktop, &test_probe(&root, name), &mut app).await;
    }
    let opened = query(&mut client, Some(DesktopSelector::Live {})).await;
    let window_titled = |title: &str| {
        let window = opened
            .windows
            .iter()
            .find(|window| window.title.as_deref() == Some(title));
        window.unwrap().id.clone()
    };
    let windows = ["one", "two"].map(|key| window_titled(&format!("Waldo Qt window {key}")));
    let narrow = |window: &WindowId| Action::Window {
        window_id: window.clone(),
        operation: WindowOperation::SetSize {
            width: 800,
            height: 900,
        },
    };
    let before = observe(&mut client, &desktop).await;
    act(&mut client, &before, windows.iter().map(narrow).collect()).await;

    // Whichever window has focus, each is worked by its own elements.
    for (key, other, window) in [("one", "two", &windows[0]), ("two", "one", &windows[1])] {
        let untouched = recorded_fields(&record)[other].clone();
        let frame = observe_named(
            &mut client,
            &desktop,
            window,
            &[
                "Waldo Qt field",
                "Waldo Qt choices",
                "Beta",
                "Waldo Qt level",
                "Waldo Qt button",
            ],
        )
        .await;
        let element = |name: &str| {
            let mut named = frame
                .accessibility
                .iter()
                .filter(|node| node.name.as_deref() == Some(name));
            let node = named.next().unwrap();
            assert!(named.next().is_none(), "{name} is listed twice: {frame:?}");
            assert_eq!(node.window_id.as_ref(), Some(window), "{node:?}");
            node
        };
        let button = element("Waldo Qt button");
        let press_button = Action::Accessibility {
            element: button.handle.clone(),
            operation: AccessibilityOperation::Invoke {
                action: button.actions[0].clone(),
            },
        };
        let on = |name: &str, operation| Action::Accessibility {
            element: element(name).handle.clone(),
            operation,
        };
        act(
            &mut client,
            &frame,
            vec![
                set_text(&element("Waldo Qt field").handle, "\u{e9}t\u{e9}"),
                on("Beta", AccessibilityOperation::Select {}),
                on(
                    "Waldo Qt level",
                    AccessibilityOperation::SetValue { value: "7".into() },
                ),
                // Each press is one of its own, though the button shows the
                // one before for a moment.
                press_button.clone(),
                press_button.clone(),
                press_button,
            ],
        )
        .await;
        let worked = serde_json::json!({
            "text": "\u{e9}t\u{e9}", "pressed": 3, "chosen": "Beta", "level": 7,
        });
        eventually("the window's controls to show the actions", || {
            (recorded_fields(&record)[key] == worked).then_some(())
        })
        .await;
        assert_eq!(recorded_fields(&record)[other], untouched);
    }
}

/// The command that opens the windows of `qt_controls.py` on `ambient`.
fn qt_controls(ambient: &PrivateDesktop, record: &Path) -> Command {
    let environment = ambient.launch_environment();
    let mut command = Command::new("python3");
    command
        .arg(
            Path::new("tests/fixtures/qt_controls.py")
                .canonicalize()
                .unwrap(),
        )
        .arg(record);
    for name in environment.unset {
        command.env_remove(name);
    }
    command
        .envs(environment.set)
        .env("QT_QPA_PLATFORM", "wayland")
        // Qt publishes no elements until the session says that an assistive
        // technology is in use, which this one does not.
        .env("QT_LINUX_ACCESSIBILITY_ALWAYS_ON", "1");
    command
}

#[tokio::test]
#[ignore = "requires Niri, Xvfb, AT-SPI, PySide6 and a systemd user manager"]
async fn qt_windows_of_one_title_are_given_their_own_elements_or_none() {
    let root = TestDirectory::new("wdqs");
    let ambient =
        PrivateDesktop::start(&DesktopSpec::in_directory(root.0.join("ambient"))).unwrap();
    let socket = root.0.join("controller.sock");
    let _daemon = Process(daemon_command(&socket, &ambient).spawn().unwrap());
    let mut client = connect_daemon(&socket, "qt-one-title").await;
    let desktop = query(&mut client, Some(DesktopSelector::Live {})).await;

    // Two of the windows have the same controls. The third has none, and Qt
    // publishes no accessible window for it. With no title bar of Qt's own,
    // the others' extents are their windows' sizes.
    let record = root.record("plain.json");
    let mut command = qt_controls(&ambient, &record);
    command
        .arg("Document")
        .env("QT_WAYLAND_DISABLE_WINDOWDECORATION", "1");
    let mut app = Process(command.spawn().unwrap());
    let opened = windows_opened(&mut client, &mut app, 3).await;
    let sizes = [(900, 900), (500, 700), (300, 400)];
    resize(&mut client, &desktop, &opened, &sizes, &record, 1.0).await;
    let recorded = recorded_fields(&record);
    let [one, two, bare] = ["one", "two", "bare"].map(|key| {
        let position = sizes
            .iter()
            .position(|size| shows(&recorded, key, *size, 1.0));
        opened[position.unwrap()].clone()
    });

    // While one of the windows of that title has no accessible window, either
    // of the others' may be that one's.
    for window in [&one, &two, &bare] {
        assert_refused(&mut client, &desktop, window, SIZES_DO_NOT_TELL).await;
    }

    // Once it has closed, each window is worked by its own elements.
    let before = observe(&mut client, &desktop).await;
    let close = Action::Window {
        window_id: bare,
        operation: WindowOperation::Close {},
    };
    act(&mut client, &before, vec![close]).await;
    for (key, other, window) in [("one", "two", &one), ("two", "one", &two)] {
        let untouched = recorded_fields(&record)[other].clone();
        let frame = observe_named(&mut client, &desktop, window, &["Waldo Qt field"]).await;
        let mut fields = frame
            .accessibility
            .iter()
            .filter(|node| node.name.as_deref() == Some("Waldo Qt field"));
        let field = fields.next().unwrap().handle.clone();
        assert!(fields.next().is_none(), "{frame:?}");
        act(&mut client, &frame, vec![set_text(&field, key)]).await;
        eventually("the window's own field to hold the text", || {
            (recorded_fields(&record)[key]["text"] == key).then_some(())
        })
        .await;
        assert_eq!(recorded_fields(&record)[other], untouched);
    }
    let alike = [(700, 700), (700, 700)];
    let windows = [one, two];
    resize(&mut client, &desktop, &windows, &alike, &record, 1.0).await;
    for window in &windows {
        assert_refused(&mut client, &desktop, window, SIZES_DO_NOT_TELL).await;
    }
    drop(app);

    // Qt leaves the title bar it draws out of the extents it publishes, and
    // gives them in units of its own where it is told to scale. Those of the
    // larger window can then be nearer the smaller's size than its own.
    for (scale, sizes) in [
        (1.0, [(620, 460), (560, 400)]),
        (1.5, [(900, 640), (600, 480)]),
    ] {
        let record = root.record(&format!("scaled-{scale}.json"));
        let mut command = qt_controls(&ambient, &record);
        command
            .args(["Document", "two"])
            .env("QT_SCALE_FACTOR", scale.to_string());
        let mut app = Process(command.spawn().unwrap());
        let windows = windows_opened(&mut client, &mut app, 2).await;
        resize(&mut client, &desktop, &windows, &sizes, &record, scale).await;
        for window in &windows {
            assert_refused(&mut client, &desktop, window, SIZES_DO_NOT_TELL).await;
        }
    }
}

/// What a limitation says where more than one accessible window carries the
/// title of the window asked for.
const SIZES_DO_NOT_TELL: &str = "sizes do not tell them apart";

/// The windows of the Qt fixture `app`, all titled "Document", once it has
/// opened `count` and those of any before it have gone.
async fn windows_opened(
    client: &mut ControllerClient,
    app: &mut Process,
    count: usize,
) -> Vec<WindowId> {
    let pid = app.0.id();
    let deadline = Instant::now() + FIXTURE_DEADLINE;
    loop {
        let windows = query(client, Some(DesktopSelector::Live {})).await.windows;
        let own = |window: &WindowState| {
            window.pid == Some(pid) && window.title.as_deref() == Some("Document")
        };
        if windows.len() == count && windows.iter().all(own) {
            return windows.into_iter().map(|window| window.id).collect();
        }
        assert_eq!(app.0.try_wait().unwrap(), None, "the fixture exited");
        assert!(Instant::now() < deadline, "{windows:?} opened");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Whether the Qt fixture's `recorded` size for `key`, which it gives in
/// units `scale` times a logical pixel, is that of a window Niri shows as
/// `size`, with or without the title bar Qt draws.
fn shows(recorded: &serde_json::Value, key: &str, size: (u32, u32), scale: f64) -> bool {
    let short_by = |index: usize, side: u32| {
        let held = recorded["sizes"][key][index].as_f64().unwrap_or_default();
        f64::from(side) - held * scale
    };
    (-2.0..20.0).contains(&short_by(0, size.0)) && (-2.0..60.0).contains(&short_by(1, size.1))
}

/// Gives each of the Qt fixture's `windows` its size, and waits until Niri
/// and the application both show it.
async fn resize(
    client: &mut ControllerClient,
    desktop: &QueryResult,
    windows: &[WindowId],
    sizes: &[(u32, u32)],
    record: &Path,
    scale: f64,
) {
    let before = observe(client, desktop).await;
    let set_size = |(window, size): (&WindowId, &(u32, u32))| Action::Window {
        window_id: window.clone(),
        operation: WindowOperation::SetSize {
            width: size.0,
            height: size.1,
        },
    };
    act(
        client,
        &before,
        windows.iter().zip(sizes).map(set_size).collect(),
    )
    .await;
    let deadline = Instant::now() + FIXTURE_DEADLINE;
    loop {
        let current = query(client, Some(DesktopSelector::Live {})).await.windows;
        let recorded = recorded_fields(record);
        let has_size = |(id, size): (&WindowId, &(u32, u32))| {
            let window = current.iter().find(|window| window.id == *id).unwrap();
            window.logical_size.is_some_and(|held| {
                held.width == f64::from(size.0) && held.height == f64::from(size.1)
            })
        };
        let recorded_as = |size: &(u32, u32)| {
            ["one", "two", "bare"]
                .iter()
                .filter(|key| shows(&recorded, key, *size, scale))
                .count()
        };
        if windows.iter().zip(sizes).all(has_size)
            && sizes.iter().all(|size| {
                recorded_as(size) == sizes.iter().filter(|other| *other == size).count()
            })
        {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{windows:?} were not given {sizes:?}: {current:?} {recorded}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Checks that an observation of `window` gives none of its elements and says
/// that its tree was not found, for `reason`.
async fn assert_refused(
    client: &mut ControllerClient,
    desktop: &QueryResult,
    window: &WindowId,
    reason: &str,
) {
    let frame = observe_elements(client, desktop, Some(window)).await;
    assert!(!frame.accessibility_available, "{frame:?}");
    assert!(frame.accessibility.is_empty(), "{frame:?}");
    let limitation = frame.accessibility_limitation.unwrap();
    assert!(
        limitation.starts_with("the window's accessibility tree was not found")
            && limitation.contains(reason),
        "{limitation}"
    );
}

/// An observation of the elements of `window` that lists every name given.
async fn observe_named(
    client: &mut ControllerClient,
    desktop: &QueryResult,
    window: &WindowId,
    names: &[&str],
) -> Observation {
    let deadline = Instant::now() + FIXTURE_DEADLINE;
    loop {
        let frame = observe_elements(client, desktop, Some(window)).await;
        let listed = |name: &&str| {
            frame
                .accessibility
                .iter()
                .any(|node| node.name.as_deref() == Some(*name))
        };
        if names.iter().all(listed) {
            return frame;
        }
        assert!(
            Instant::now() < deadline,
            "{names:?} were never all listed: {:?}, {:?}",
            frame.accessibility,
            frame.accessibility_limitation
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
#[ignore = "requires Niri, Xvfb, AT-SPI, GTK 4 PyGObject and a systemd user manager"]
async fn an_application_that_stopped_answering_holds_no_call_and_no_stop() {
    let root = TestDirectory::new("wdhung");
    let ambient =
        PrivateDesktop::start(&DesktopSpec::in_directory(root.0.join("ambient"))).unwrap();
    let socket = root.0.join("controller.sock");
    let _daemon = Process(daemon_command(&socket, &ambient).spawn().unwrap());
    let mut client = connect_daemon(&socket, "hung-application").await;
    let desktop = query(&mut client, Some(DesktopSelector::Live {})).await;

    let record = root.record("text-entry.json");
    let environment = ambient.launch_environment();
    let mut command = Command::new("python3");
    command
        .arg(
            Path::new("tests/fixtures/text_entry.py")
                .canonicalize()
                .unwrap(),
        )
        .arg(&record);
    for name in environment.unset {
        command.env_remove(name);
    }
    command.envs(environment.set).env("GTK_A11Y", "atspi");
    let mut app = Process(command.spawn().unwrap());
    let probe = test_probe(&root, "Waldo text entry probe");
    wait_for_window(&mut client, &desktop, &probe, &mut app).await;
    let deadline = Instant::now() + FIXTURE_DEADLINE;
    let (ready, field) = loop {
        let frame = observe(&mut client, &desktop).await;
        let field = frame
            .accessibility
            .iter()
            .find(|node| node.name.as_deref() == Some("Waldo field B"))
            .map(|node| node.handle.clone());
        if let Some(field) = field {
            break (frame, field);
        }
        assert!(
            Instant::now() < deadline,
            "field B was never observed: {:?}",
            frame.accessibility_limitation
        );
        tokio::time::sleep(Duration::from_millis(30)).await;
    };
    let focus_field = || Action::Accessibility {
        element: field.clone(),
        operation: AccessibilityOperation::Focus {},
    };
    let act_request = |request_id: u64, actions: Vec<Action>| ClientMessage::Act {
        request_id: RequestId::new(request_id),
        request: ActRequest::new(ready.id, actions),
    };
    let observe_request = |request_id: u64| ClientMessage::Observe {
        request_id: RequestId::new(request_id),
        request: ObserveRequest {
            include_accessibility: true,
            ..ObserveRequest::new(
                SourceSelector::Output {
                    output_id: desktop.outputs[0].id.clone(),
                },
                Some(DesktopSelector::Existing {
                    desktop_id: desktop.desktop_id,
                }),
            )
        },
    };
    let timed = async |client: &mut ControllerClient, message: ClientMessage| {
        let started = Instant::now();
        let reply = request(client, message).await;
        let waited = started.elapsed();
        assert!(waited < HUNG_APPLICATION_DEADLINE, "{waited:?}: {reply:?}");
        reply
    };

    let _stopped = Stopped::stop(&app);

    // An observation comes back saying the application did not answer.
    let reply = timed(&mut client, observe_request(10)).await;
    let ServerMessage::Observed { observation, .. } = reply else {
        panic!("Observe failed: {reply:?}");
    };
    let limitation = observation.accessibility_limitation.unwrap_or_default();
    assert!(limitation.contains("did not answer"), "{limitation}");

    // An accessibility action is refused, with nothing sent to act.
    let reply = timed(&mut client, act_request(11, vec![focus_field()])).await;
    let ServerMessage::Acted { result, .. } = reply else {
        panic!("Act failed: {reply:?}");
    };
    let receipt = &result.receipts[0];
    assert_eq!(
        (receipt.status, receipt.route),
        (ReceiptStatus::Failed, None),
        "{receipt:?}"
    );
    let message = &receipt.error.as_ref().unwrap().message;
    assert!(message.contains("did not answer"), "{message}");

    // Text entry does not wait on the stopped application to find focus.
    let reply = timed(
        &mut client,
        act_request(
            12,
            vec![Action::Text {
                text: "x".into(),
                route: waldo_protocol::TextRoutePreference::Automatic,
            }],
        ),
    )
    .await;
    let ServerMessage::Acted { result, .. } = reply else {
        panic!("Act failed: {reply:?}");
    };
    assert_eq!(
        result.receipts[0].route,
        Some(waldo_protocol::ActionRoute::VirtualKeyboard),
        "{result:?}"
    );

    // A Stop overtakes an Act waiting on the stopped application, and the
    // lease is free while the application is still stopped.
    let released = request(
        &mut client,
        ClientMessage::Stop {
            request_id: RequestId::new(13),
            request: waldo_protocol::StopRequest {},
        },
    )
    .await;
    assert!(
        matches!(released, ServerMessage::Stopped { .. }),
        "{released:?}"
    );
    let driver = waldo_socket::PipelinedControllerClient::connect(
        &socket,
        ClientId::new("hung-driver").unwrap(),
    )
    .await
    .unwrap();
    // Had the Stop waited for the call under way, that would have run out its
    // own limit and said that the application did not answer. A busy machine
    // can also bring one Stop too late, so that is given further rounds.
    const ROUNDS: u64 = 4;
    for round in 2..2 + ROUNDS {
        let observed = driver.request(observe_request(round * 10)).await.unwrap();
        let ServerMessage::Observed { observation, .. } = observed else {
            panic!("Observe failed: {observed:?}");
        };
        let blocked = driver
            .send(ClientMessage::Act {
                request_id: RequestId::new(round * 10 + 1),
                request: ActRequest::new(observation.id, vec![focus_field()]),
            })
            .await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let stopped = driver
            .request(ClientMessage::Stop {
                request_id: RequestId::new(round * 10 + 2),
                request: waldo_protocol::StopRequest {},
            })
            .await
            .unwrap();
        let ServerMessage::Stopped { result, .. } = stopped else {
            panic!("Stop failed: {stopped:?}");
        };
        assert_eq!(result.released_sessions.len(), 1, "{result:?}");
        let after = query(
            &mut client,
            Some(DesktopSelector::Existing {
                desktop_id: desktop.desktop_id,
            }),
        )
        .await;
        assert_eq!(after.driving_session, None);
        assert!(
            app.0.try_wait().unwrap().is_none(),
            "the application must still be stopped, not gone"
        );
        let ServerMessage::Acted { result, .. } = blocked.response().await.unwrap() else {
            panic!("the overtaken Act was not answered");
        };
        // A Stop that came before the application was asked says otherwise,
        // or leaves an action that was never begun without an error.
        let overtaken = result.receipts[0].error.as_ref().is_some_and(|error| {
            error.code == ErrorCode::Cancelled
                && error.message.contains("before the application answered")
        });
        if overtaken {
            assert_eq!(result.stop_reason, waldo_protocol::StopReason::Cancelled);
            return;
        }
        eprintln!("the Stop did not overtake the Act: {result:?}");
    }
    panic!("no Stop overtook the Act waiting on the stopped application");
}

#[tokio::test]
#[ignore = "requires Niri, Xvfb, AT-SPI, GTK 4 PyGObject and a systemd user manager"]
async fn real_backends_address_three_nested_desktops_independently() {
    let root = TestDirectory::new("wds");
    let mut spec = DesktopSpec::in_directory(root.0.join("ambient"));
    spec.output_width = 800;
    spec.output_height = 600;
    let ambient = PrivateDesktop::start(&spec).unwrap();
    let [a, b, c, outside] = [
        ("Waldo probe crimson", [220, 0, 0], "a", 300.0, 300.0),
        ("Waldo probe green", [0, 200, 0], "b", 600.0, 450.0),
        ("Waldo probe blue", [0, 0, 220], "c", 900.0, 600.0),
        ("Waldo probe ambient", [180, 90, 0], "d", 0.0, 0.0),
    ]
    .map(|(name, colour, key, x, y)| Probe {
        name,
        colour,
        key,
        position: LogicalPoint { x, y },
        log: root.record(key),
    });
    let mut ambient_command = outside.program(&ambient, "ambient");
    ambient_command.stdin(Stdio::piped());
    let mut ambient_app = outside.spawn(ambient_command);
    ambient.adopt_launched(ambient_app.0.id()).unwrap();
    ambient_app
        .0
        .stdin
        .take()
        .unwrap()
        .write_all(b"start\n")
        .unwrap();

    let socket = root.0.join("controller.sock");
    let mut daemon = Process(daemon_command(&socket, &ambient).spawn().unwrap());
    eventually("waldod's socket", || socket.exists().then_some(())).await;
    let connect = |name| {
        let socket = &socket;
        async move {
            ControllerClient::connect(socket, ClientId::new(name).unwrap())
                .await
                .unwrap()
        }
    };
    let (mut first, mut second, mut third, mut live) = tokio::join!(
        connect("first"),
        connect("second"),
        connect("third"),
        connect("live")
    );

    let (one, two, three) = tokio::join!(
        query(&mut first, None),
        query(&mut second, None),
        query(&mut third, None)
    );
    let ambient_query = query(&mut live, Some(DesktopSelector::Live {})).await;
    assert_eq!(ambient_query.outputs[0].logical_bounds.width, 800.0);
    for desktop in [&one, &two, &three] {
        assert_eq!(desktop.outputs[0].logical_bounds.width, 1920.0);
    }

    let (mut app_a, mut app_b, mut app_c) = (
        a.launch(&ambient, &socket, &one, "wayland"),
        b.launch(&ambient, &socket, &two, "wayland"),
        c.launch(&ambient, &socket, &three, "wayland"),
    );
    let (frame_a, frame_b, frame_c, frame_outside) = tokio::join!(
        ready_frame(&mut first, &one, &a),
        ready_frame(&mut second, &two, &b),
        ready_frame(&mut third, &three, &c),
        ready_frame(&mut live, &ambient_query, &outside),
    );
    let outside_setup = act(
        &mut live,
        &frame_outside,
        vec![Action::ClipboardWrite {
            mime_type: CLIPBOARD_MIME.into(),
            data_base64: STANDARD.encode(outside.name),
        }],
    )
    .await;
    let outside_frame = outside_setup.observation.unwrap();
    assert!(outside.input().is_empty());

    // Hold the final actions until all three batches are pending, then
    // release two and leave the third waiting on its own process.
    let start_gate = || {
        Process(
            Command::new("cat")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .spawn()
                .unwrap(),
        )
    };
    let mut pair_gate = start_gate();
    let mut blue_gate = start_gate();
    let (a_result, b_result, c_result) = {
        let a_batch = act_on_probe(&mut first, &one, &frame_a, &a, pair_gate.0.id());
        let b_batch = act_on_probe(&mut second, &two, &frame_b, &b, pair_gate.0.id());
        let c_batch = act_on_probe(&mut third, &three, &frame_c, &c, blue_gate.0.id());
        tokio::pin!(a_batch, b_batch, c_batch);
        tokio::select! {
            biased;
            result = &mut a_batch => panic!("crimson batch answered before release: {result:?}"),
            result = &mut b_batch => panic!("green batch answered before release: {result:?}"),
            result = &mut c_batch => panic!("blue batch answered before release: {result:?}"),
            () = async {
                eventually("press, release and key on all three desktops", || {
                    [&a, &b, &c].iter().all(|probe| probe.input().lines().count() >= 3).then_some(())
                }).await;
            } => {}
        }
        for probe in [&a, &b, &c] {
            assert_eq!(
                probe.input(),
                probe.expected_input(),
                "input on {}",
                probe.name
            );
        }
        drop(pair_gate.0.stdin.take());
        assert!(pair_gate.wait().await.success());
        let (a_result, b_result) = tokio::select! {
            biased;
            result = &mut c_batch => panic!("blue batch answered while its gate was held: {result:?}"),
            results = tokio::time::timeout(FIXTURE_DEADLINE, async { tokio::join!(a_batch, b_batch) }) => {
                results.expect("released batches did not answer while the blue process was held")
            },
        };
        drop(blue_gate.0.stdin.take());
        assert!(blue_gate.wait().await.success());
        (a_result, b_result, c_batch.await)
    };
    assert!(
        outside.input().is_empty(),
        "input reached the ambient desktop"
    );
    let (after_a, after_b, after_c) = (
        a_result.observation.unwrap(),
        b_result.observation.unwrap(),
        c_result.observation.unwrap(),
    );
    for (before, after, probe) in [
        (&frame_a, &after_a, &a),
        (&frame_b, &after_b, &b),
        (&frame_c, &after_c, &c),
    ] {
        assert_eq!(after.desktop_id, before.desktop_id);
        probe.assert_frame(after);
    }
    // GTK reads each compositor's clipboard independently of Waldo.
    tokio::join!(
        a.assert_native_clipboard(),
        b.assert_native_clipboard(),
        c.assert_native_clipboard(),
        outside.assert_native_clipboard(),
    );
    tokio::join!(
        assert_clipboard(&mut first, &after_a, &a),
        assert_clipboard(&mut second, &after_b, &b),
        assert_clipboard(&mut third, &after_c, &c),
        assert_clipboard(&mut live, &outside_frame, &outside),
    );

    // The compositor IPC action must also stay on the named desktop.
    // The initial workspace IDs can be identical on independent Niris.
    let active_workspace = |desktop: &QueryResult| {
        desktop
            .workspaces
            .iter()
            .find(|workspace| workspace.active)
            .unwrap()
            .id
    };
    let selected = |desktop: &QueryResult| {
        Some(DesktopSelector::Existing {
            desktop_id: desktop.desktop_id,
        })
    };
    let current = query(&mut second, selected(&two)).await;
    let destination = current
        .workspaces
        .iter()
        .find(|workspace| !workspace.active)
        .unwrap()
        .id;
    act(
        &mut second,
        &after_b,
        vec![Action::Workspace {
            workspace_id: destination,
            operation: WorkspaceOperation::Focus {},
        }],
    )
    .await;
    assert_eq!(
        active_workspace(&query(&mut second, selected(&two)).await),
        destination
    );
    assert_eq!(
        active_workspace(&query(&mut first, selected(&one)).await),
        active_workspace(&one)
    );
    assert_eq!(
        active_workspace(&query(&mut third, selected(&three)).await),
        active_workspace(&three)
    );
    assert_eq!(
        active_workspace(&query(&mut live, selected(&ambient_query)).await),
        active_workspace(&ambient_query)
    );

    let (pid_a, pid_b, pid_c) = tokio::join!(a.descendant(), b.descendant(), c.descendant());
    assert!(
        [pid_a, pid_b, pid_c]
            .into_iter()
            .all(|pid| !process_gone(pid))
    );
    end_desktop(&mut live, two.desktop_id).await;
    assert!(!app_b.wait().await.success());
    eventually(
        "only the named desktop's detached application to exit",
        || process_gone(pid_b).then_some(()),
    )
    .await;
    assert!(!process_gone(pid_a));
    assert!(!process_gone(pid_c));
    assert!(app_a.0.try_wait().unwrap().is_none());
    assert!(app_c.0.try_wait().unwrap().is_none());

    let desktop_root = root.0.join("desktops");
    let remaining: Vec<_> = fs::read_dir(&desktop_root)
        .unwrap()
        .map(|entry| {
            let ipc = fs::read_dir(entry.unwrap().path())
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .find(|path| {
                    path.file_name()
                        .unwrap()
                        .as_encoded_bytes()
                        .starts_with(b"niri.")
                        && path
                            .extension()
                            .is_some_and(|extension| extension == "sock")
                })
                .expect("nested Niri IPC socket");
            X11File::for_desktop(&DesktopEndpoints::new(PathBuf::new(), ipc, String::new()))
        })
        .collect();
    assert_eq!(remaining.len(), 2);
    let ambient_x11 = X11File::for_desktop(ambient.endpoints());
    // Niri starts the program that serves X11 when a client first
    // connects, and an agent's desktop may stand with one when its
    // controller dies.
    let x11_app = if remaining.iter().any(|files| !files.is_empty()) {
        let probe = test_probe(&root, "Waldo X11 probe at controller death");
        let mut app = probe.launch(&ambient, &socket, &one, "x11");
        wait_for_window(&mut first, &one, &probe, &mut app).await;
        Some(app)
    } else {
        None
    };

    // A SIGKILL bypasses the daemon's orderly shutdown. The runtime
    // supervisor still has to close its remaining private desktops.
    daemon.0.kill().unwrap();
    assert!(!daemon.wait().await.success());
    assert!(!app_a.wait().await.success());
    assert!(!app_c.wait().await.success());
    if let Some(mut app) = x11_app {
        assert!(!app.wait().await.success());
    }
    eventually(
        "private runtime directories and detached applications to go",
        || {
            let root_is_empty = fs::read_dir(&desktop_root).unwrap().next().is_none();
            (root_is_empty && process_gone(pid_a) && process_gone(pid_c)).then_some(())
        },
    )
    .await;
    for file in remaining.iter().flatten() {
        assert!(!file.remains(), "left {}", file.path.display());
    }
    for file in ambient_x11 {
        assert!(file.remains(), "removed {}", file.path.display());
    }
    assert!(ambient_app.0.try_wait().unwrap().is_none());
    assert!(ambient.endpoints().connect_wayland().is_ok());
    assert_eq!(ambient.end(), None);
    assert!(!ambient_app.wait().await.success());
}

#[tokio::test]
#[ignore = "requires the private desktop runtime, GTK 4 PyGObject and Niri X11 support"]
async fn x11_launch_opens_a_window_only_on_its_private_desktop() {
    let root = TestDirectory::new("wdx");
    let ambient =
        PrivateDesktop::start(&DesktopSpec::in_directory(root.0.join("ambient"))).unwrap();
    let socket = root.0.join("controller.sock");
    let _daemon = Process(daemon_command(&socket, &ambient).spawn().unwrap());
    let mut owner = connect_daemon(&socket, "x11-owner").await;
    let mut sibling = connect_daemon(&socket, "x11-sibling").await;

    let live = query(&mut owner, Some(DesktopSelector::Live {})).await;
    assert!(
        live.capabilities.x11.available,
        "{:?}",
        live.capabilities.x11
    );
    let target = query(&mut owner, Some(DesktopSelector::Private {})).await;
    let other = query(&mut sibling, Some(DesktopSelector::Private {})).await;
    for desktop in [&target, &other] {
        assert!(
            desktop.capabilities.x11.available,
            "{:?}",
            desktop.capabilities.x11
        );
    }
    assert_ne!(target.desktop_id, other.desktop_id);

    // The fixture starts with the ambient DISPLAY. Only a successful
    // PrepareLaunch into the target can map its X11 window there.
    let probe = test_probe(&root, "Waldo private X11 probe");
    let mut app = probe.launch(&ambient, &socket, &target, "x11");
    wait_for_window(&mut owner, &target, &probe, &mut app).await;
    let other_now = query(&mut sibling, Some(DesktopSelector::Private {})).await;
    let live_now = query(&mut owner, Some(DesktopSelector::Live {})).await;
    assert_eq!(other_now.desktop_id, other.desktop_id);
    assert!(!has_window(&other_now, probe.name));
    assert!(!has_window(&live_now, probe.name));

    end_desktop(&mut owner, target.desktop_id).await;
    end_desktop(&mut sibling, other.desktop_id).await;
    assert!(!app.wait().await.success());
}

#[tokio::test]
#[ignore = "requires the private desktop runtime, GTK 4 PyGObject and Niri X11 support"]
async fn an_x11_window_takes_its_accessibility_tree_from_the_process_its_x_server_names() {
    let root = TestDirectory::new("wdo");
    let ambient =
        PrivateDesktop::start(&DesktopSpec::in_directory(root.0.join("ambient"))).unwrap();
    let socket = root.0.join("controller.sock");
    let _daemon = Process(daemon_command(&socket, &ambient).spawn().unwrap());
    let mut client = connect_daemon(&socket, "x11-tree").await;
    let desktop = query(&mut client, Some(DesktopSelector::Private {})).await;
    assert!(
        desktop.capabilities.x11.available,
        "{:?}",
        desktop.capabilities.x11
    );

    // Niri lists both windows under the X11 bridge's process, so only the
    // X server's record of who created each tells their trees apart. The
    // decoy holds other accessible content, so the tree read shows which
    // process was named.
    let decoy = Probe {
        log: root.record("decoy"),
        ..test_probe(&root, "Waldo probe X11 decoy")
    };
    let mut decoy_app = decoy.launch(&ambient, &socket, &desktop, "x11");
    wait_for_window(&mut client, &desktop, &decoy, &mut decoy_app).await;
    let probe = test_probe(&root, "Waldo probe X11 owner");
    let mut app = probe.launch(&ambient, &socket, &desktop, "x11");
    wait_for_window(&mut client, &desktop, &probe, &mut app).await;

    let deadline = Instant::now() + FIXTURE_DEADLINE;
    let frame = loop {
        let frame = observe(&mut client, &desktop).await;
        let labels: Vec<String> = frame
            .accessibility
            .iter()
            .filter_map(|node| node.name.clone())
            .filter(|name| name.starts_with("Waldo probe "))
            .collect();
        if labels.iter().any(|label| label == probe.name) {
            break frame;
        }
        assert!(
            Instant::now() < deadline,
            "no accessible tree of {} (labels {labels:?}, limitation {:?})",
            probe.name,
            frame.accessibility_limitation
        );
        tokio::time::sleep(Duration::from_millis(40)).await;
    };
    let current = query(
        &mut client,
        Some(DesktopSelector::Existing {
            desktop_id: desktop.desktop_id,
        }),
    )
    .await;
    let focused = current
        .windows
        .iter()
        .find(|window| window.focused)
        .expect("the observed window is focused");
    assert_eq!(focused.title.as_deref(), Some(probe.name));
    let served_by = fs::read_link(format!("/proc/{}/exe", focused.pid.unwrap())).unwrap();
    assert!(
        served_by.ends_with("xwayland-satellite"),
        "Niri names the X11 bridge as the window's process, not {}",
        served_by.display()
    );
    assert!(frame.accessibility_available);
    assert!(
        frame
            .accessibility
            .iter()
            .filter_map(|node| node.name.as_deref())
            .filter(|name| name.starts_with("Waldo probe "))
            .all(|name| name == probe.name),
        "{:?}",
        frame.accessibility
    );

    end_desktop(&mut client, desktop.desktop_id).await;
    assert!(!app.wait().await.success());
    assert!(!decoy_app.wait().await.success());
}

#[tokio::test]
#[ignore = "requires the private desktop runtime and GTK 4 PyGObject"]
async fn missing_x11_programs_leave_a_usable_wayland_desktop() {
    let root = TestDirectory::new("wdw");
    let ambient =
        PrivateDesktop::start(&DesktopSpec::in_directory(root.0.join("ambient"))).unwrap();
    let socket = root.0.join("controller.sock");
    let programs = root.0.join("bin");
    fs::create_dir(&programs).unwrap();
    let search = env::var_os("PATH").unwrap();
    // Restrict the daemon and its descendants, even on a host that serves X11.
    for program in PREREQUISITES
        .iter()
        .map(|item| item.program)
        .chain(["sh", "mkdir", "rm", "sleep"])
    {
        let executable = env::split_paths(&search)
            .map(|directory| directory.join(program))
            .find(|path| {
                path.metadata().is_ok_and(|metadata| {
                    metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
                })
            })
            .unwrap_or_else(|| panic!("test prerequisite {program} is missing"));
        symlink(executable.canonicalize().unwrap(), programs.join(program)).unwrap();
    }
    let _daemon = Process(
        daemon_command(&socket, &ambient)
            .env("PATH", &programs)
            .spawn()
            .unwrap(),
    );
    let mut owner = connect_daemon(&socket, "wayland-owner").await;

    let desktop = query(&mut owner, Some(DesktopSelector::Private {})).await;
    let x11 = &desktop.capabilities.x11;
    assert!(!x11.available, "{x11:?}");
    assert!(
        x11.limitation
            .as_deref()
            .is_some_and(|reason| reason.contains("xwayland-satellite") && reason.contains("PATH")),
        "{x11:?}"
    );
    let probe = test_probe(&root, "Waldo Wayland without X11");
    // Use an inert value even on hosts with no live X display. The fixture
    // inspects the environment after the launcher has exec'd it.
    let mut command = probe.launch_command(&ambient, &socket, &desktop, "wayland");
    command.env("DISPLAY", ":65535");
    let mut app = probe.spawn(command);
    wait_for_window(&mut owner, &desktop, &probe, &mut app).await;
    assert_eq!(
        fs::read_to_string(probe.log.with_extension("display")).unwrap(),
        "null"
    );

    end_desktop(&mut owner, desktop.desktop_id).await;
    assert!(!app.wait().await.success());
}

#[tokio::test]
#[ignore = "requires the private desktop runtime and GTK 4 PyGObject"]
async fn daemon_idle_override_closes_the_desktop_and_its_application() {
    let root = TestDirectory::new("wdi-cli");
    let ambient =
        PrivateDesktop::start(&DesktopSpec::in_directory(root.0.join("ambient"))).unwrap();
    let socket = root.0.join("controller.sock");
    let mut daemon = Process(
        daemon_command(&socket, &ambient)
            .args(["--private-desktop-idle-timeout-seconds", "5"])
            .spawn()
            .unwrap(),
    );
    let mut owner = connect_daemon(&socket, "idle-owner").await;
    let desktop = query(&mut owner, Some(DesktopSelector::Private {})).await;
    let probe = test_probe(&root, "Waldo idle desktop probe");
    let mut app = probe.launch(&ambient, &socket, &desktop, "wayland");
    wait_for_window(&mut owner, &desktop, &probe, &mut app).await;

    // Keep the owner connected without using its desktop. The application
    // must go while the daemon is still running.
    assert!(!app.wait().await.success());
    assert!(daemon.0.try_wait().unwrap().is_none());
    eventually("the expired desktop's directory to go", || {
        fs::read_dir(root.0.join("desktops"))
            .ok()?
            .next()
            .is_none()
            .then_some(())
    })
    .await;
    let live = query(&mut owner, Some(DesktopSelector::Live {})).await;
    assert!(
        live.desktops
            .iter()
            .all(|entry| entry.id != desktop.desktop_id)
    );
}

#[tokio::test]
#[ignore = "requires Niri, Xvfb, AT-SPI, GTK 4 PyGObject, wl-paste and a systemd user manager"]
async fn a_clipboard_reader_that_stops_reading_holds_neither_the_paste_nor_the_stop() {
    let root = TestDirectory::new("wdstall");
    let ambient =
        PrivateDesktop::start(&DesktopSpec::in_directory(root.0.join("ambient"))).unwrap();
    let socket = root.0.join("controller.sock");
    let _daemon = Process(daemon_command(&socket, &ambient).spawn().unwrap());
    let mut client = connect_daemon(&socket, "stalled-reader").await;
    let desktop = query(&mut client, Some(DesktopSelector::Live {})).await;

    let record = root.record("text-entry.json");
    let environment = ambient.launch_environment();
    let mut command = Command::new("python3");
    command
        .arg(
            Path::new("tests/fixtures/text_entry.py")
                .canonicalize()
                .unwrap(),
        )
        .arg(&record);
    for name in &environment.unset {
        command.env_remove(name);
    }
    command
        .envs(environment.set.clone())
        .env("GTK_A11Y", "atspi");
    let mut app = Process(command.spawn().unwrap());
    let probe = test_probe(&root, "Waldo text entry probe");
    wait_for_window(&mut client, &desktop, &probe, &mut app).await;

    // A watcher asks for every new selection, and leaves each unread until
    // the test releases it, then records how much it was given. Whatever
    // waits on the watcher therefore waits for as long as the test does.
    let asked = root.0.join("asked");
    let watched = root.0.join("watched");
    let release = root.0.join("release");
    let mut watcher = Command::new("wl-paste");
    for name in &environment.unset {
        watcher.env_remove(name);
    }
    watcher
        .envs(environment.set)
        .args(["--watch", "sh", "-c"])
        .arg(format!(
            "exec 3<&0; echo >> '{}'; \
             (while [ ! -e '{}' ]; do sleep 0.1; done; wc -c <&3 >> '{}') &",
            asked.display(),
            release.display(),
            watched.display()
        ));
    let _watcher = Process(watcher.spawn().unwrap());
    let lines = |path: &Path| fs::read_to_string(path).unwrap_or_default().lines().count();
    // The watcher is under way once it has asked for a first selection.
    let frame = observe(&mut client, &desktop).await;
    act(
        &mut client,
        &frame,
        vec![Action::ClipboardWrite {
            mime_type: CLIPBOARD_MIME.into(),
            data_base64: STANDARD.encode("previous selection"),
        }],
    )
    .await;
    eventually("the watcher to ask for a selection", || {
        (lines(&asked) > 0).then_some(())
    })
    .await;

    // Far more than a pipe holds, so serving the watcher waits on it.
    let payload = "a".repeat(400_000);
    let frame = observe(&mut client, &desktop).await;
    let reply = request(
        &mut client,
        ClientMessage::Act {
            request_id: RequestId::new(30),
            request: ActRequest::new(
                frame.id,
                vec![Action::Text {
                    text: payload.clone(),
                    route: waldo_protocol::TextRoutePreference::ClipboardPaste,
                }],
            ),
        },
    )
    .await;
    let ServerMessage::Acted { result, .. } = reply else {
        panic!("Act failed: {reply:?}");
    };

    let stopped = request(
        &mut client,
        ClientMessage::Stop {
            request_id: RequestId::new(31),
            request: waldo_protocol::StopRequest {},
        },
    )
    .await;
    let ServerMessage::Stopped { result: ended, .. } = stopped else {
        panic!("Stop failed: {stopped:?}");
    };
    assert_eq!(ended.cleanup_limitation, None);

    // The field took the paste, which GTK cuts at its length limit.
    let field = eventually("the pasted field", || {
        let recorded: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&record).unwrap_or_default())
                .unwrap_or_default();
        let length = recorded["a"].as_str()?.len();
        (length > 1000).then_some(length)
    })
    .await;
    assert!(field > 60_000, "{field}: {result:?}");

    // Once the watcher reads, it finds only what was written before it
    // stopped reading, not the rest of the paste.
    fs::write(&release, "").unwrap();
    let largest = eventually("the watcher's reads", || {
        let reads = fs::read_to_string(&watched).ok()?;
        let sizes: Vec<usize> = reads
            .lines()
            .filter_map(|line| line.trim().parse().ok())
            .collect();
        (sizes.len() >= 2 && sizes.len() == lines(&asked))
            .then(|| sizes.into_iter().max().unwrap_or_default())
    })
    .await;
    assert!(
        largest > "previous selection".len() && largest < payload.len(),
        "the stalled watcher read {largest} bytes"
    );
}

/// The first of `programs` on `PATH`.
fn installed(programs: &[&'static str]) -> &'static str {
    let path = env::var_os("PATH").unwrap_or_default();
    programs
        .iter()
        .copied()
        .find(|program| env::split_paths(&path).any(|directory| directory.join(program).is_file()))
        .unwrap_or_else(|| panic!("none of {programs:?} is on PATH"))
}

#[tokio::test]
#[ignore = "requires Niri, Xvfb, AT-SPI, GTK 4 PyGObject and a systemd user manager"]
async fn a_list_takes_a_choice_and_a_drop_down_that_would_only_highlight_it_refuses() {
    let root = TestDirectory::new("wdchoices");
    let ambient =
        PrivateDesktop::start(&DesktopSpec::in_directory(root.0.join("ambient"))).unwrap();
    let socket = root.0.join("controller.sock");
    let _daemon = Process(daemon_command(&socket, &ambient).spawn().unwrap());
    let mut client = connect_daemon(&socket, "choices").await;
    let _window = launch_gtk(&ambient, "choices.py", &[]);
    let desktop = query(&mut client, Some(DesktopSelector::Live {})).await;

    // GTK leaves a row unnamed, so the last of its list is taken, and only an
    // open drop-down's rows can be scrolled to.
    async fn last(
        client: &mut ControllerClient,
        desktop: &QueryResult,
        found: impl Fn(&AccessibilityNode) -> bool,
    ) -> (Observation, AccessibilityNode) {
        let deadline = Instant::now() + FIXTURE_DEADLINE;
        loop {
            let frame = observe_elements(client, desktop, None).await;
            if let Some(node) = frame.accessibility.iter().rfind(|node| found(node)) {
                let node = node.clone();
                return (frame, node);
            }
            assert!(Instant::now() < deadline, "{:?}", frame.accessibility);
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    let act_on = |node: AccessibilityNode, operation| Action::Accessibility {
        element: node.handle,
        operation,
    };
    let select = || waldo_protocol::AccessibilityOperation::Select {};
    let scrolls = |node: &AccessibilityNode| {
        node.role == "list item" && node.actions.iter().any(|name| name == "listitem.scroll-to")
    };

    let (frame, banana) = last(&mut client, &desktop, |node| node.role == "list item").await;
    act(&mut client, &frame, vec![act_on(banana, select())]).await;
    let (frame, small) = last(&mut client, &desktop, |node| {
        node.role == "toggle button" && node.name.as_deref() == Some("Small")
    })
    .await;
    let open = waldo_protocol::AccessibilityOperation::Invoke {
        action: small.actions[0].clone(),
    };
    act(&mut client, &frame, vec![act_on(small, open)]).await;
    let (frame, medium) = last(&mut client, &desktop, scrolls).await;
    let error = refused(&mut client, &frame, act_on(medium, select())).await;
    assert_eq!(error.code, ErrorCode::UnsupportedCapability, "{error:?}");

    let current = query(&mut client, Some(DesktopSelector::Live {})).await;
    let titles: Vec<_> = current.windows.iter().map(|w| w.title.as_deref()).collect();
    assert_eq!(titles, [Some("Waldo choices: Banana, Small")]);
}

/// Where a browser on `ambient` keeps its profile: among the desktop's own
/// files, which go with the desktop even where the test is killed.
fn browser_profile(ambient: &PrivateDesktop) -> PathBuf {
    ambient.directory().join("home/profile")
}

/// A Chromium browser with a profile of its own on `ambient`.
fn chromium(ambient: &PrivateDesktop) -> Command {
    let mut browser = Command::new(installed(&[
        "google-chrome-stable",
        "google-chrome",
        "chromium",
        "chromium-browser",
        "brave",
        "brave-browser",
    ]));
    browser
        .args(["--no-first-run", "--no-default-browser-check"])
        .arg(format!(
            "--user-data-dir={}",
            browser_profile(ambient).display()
        ));
    browser
}

/// Firefox with a profile of its own on `ambient`.
fn firefox(ambient: &PrivateDesktop) -> Command {
    let profile = browser_profile(ambient);
    fs::create_dir(&profile).unwrap();
    let mut browser = Command::new(installed(&["firefox"]));
    browser
        .args(["--no-remote", "--profile"])
        .arg(&profile)
        .env("MOZ_ENABLE_WAYLAND", "1");
    browser
}

/// Firefox in GTK's dark style, whatever the machine's own is. It then draws
/// a dark line round its window, over the ring that shows where that is.
fn dark_firefox(ambient: &PrivateDesktop) -> Command {
    let mut browser = firefox(ambient);
    browser.env("GTK_THEME", "Adwaita:dark");
    browser
}

/// Opens the page `fixture` in `browser` on `ambient`, its address ending in
/// `query`. The desktop ends the browser and removes what it wrote.
fn open_page(ambient: &PrivateDesktop, browser: Command, fixture: &str, query: &str) -> Process {
    // The browser begins once it is the desktop's, so that it starts no
    // process that is not.
    let mut launcher = Command::new("sh");
    launcher
        .args(["-c", "read -r start && exec \"$@\"", "_"])
        .arg(browser.get_program())
        .args(browser.get_args())
        .arg(page_address(fixture, query))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let environment = ambient.launch_environment();
    for name in environment.unset {
        launcher.env_remove(name);
    }
    launcher
        .envs(environment.set)
        .env("TMPDIR", ambient.directory());
    for (name, value) in browser.get_envs() {
        launcher.env(
            name,
            value.expect("no browser is started without a variable"),
        );
    }
    let mut launched = Process(launcher.spawn().unwrap());
    ambient.adopt_launched(launched.0.id()).unwrap();
    let mut start = launched.0.stdin.take().unwrap();
    start.write_all(b"start\n").unwrap();
    launched
}

fn page_address(fixture: &str, query: &str) -> String {
    let page = Path::new("tests/fixtures")
        .join(fixture)
        .canonicalize()
        .unwrap();
    format!("file://{}{query}", page.display())
}

/// A browser showing `order.html` beside a window that has focus, and what
/// the page was told.
struct OrderPage {
    client: ControllerClient,
    desktop: QueryResult,
    window: WindowId,
    focused: WindowId,
}

impl OrderPage {
    /// Opens the page in `browser` on `ambient`, then a window that takes the
    /// focus from it.
    async fn open(
        root: &TestDirectory,
        ambient: &PrivateDesktop,
        mut client: ControllerClient,
        browser: Command,
    ) -> (Self, [Process; 2]) {
        let browser = open_page(ambient, browser, "order.html", "");
        let desktop = query(&mut client, Some(DesktopSelector::Live {})).await;
        let deadline = Instant::now() + FIXTURE_DEADLINE;
        let window = loop {
            let current = query(&mut client, Some(DesktopSelector::Live {})).await;
            let opened = current.windows.iter().find(|window| {
                window
                    .title
                    .as_deref()
                    .is_some_and(|title| title.starts_with("Waldo order"))
            });
            if let Some(window) = opened {
                break window.id.clone();
            }
            assert!(Instant::now() < deadline, "no page: {:?}", current.windows);
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        let other = launch_text_entry(ambient, &root.record("other.json"));
        let (_, focused, _) = observe_field_b(&mut client, &desktop, None, None).await;
        let page = Self {
            client,
            desktop,
            window,
            focused,
        };
        (page, [browser, other])
    }

    /// An observation listing the page's element `name` in `role`, and that
    /// element, once there is one.
    async fn element(&mut self, role: &str, name: &str) -> (Observation, AccessibilityNode) {
        let deadline = Instant::now() + FIXTURE_DEADLINE;
        loop {
            let frame = observe_elements(&mut self.client, &self.desktop, Some(&self.window)).await;
            assert_eq!(frame.focus.window_id.as_ref(), Some(&self.focused));
            let found = frame
                .accessibility
                .iter()
                .find(|node| node.role == role && node.name.as_deref() == Some(name))
                .cloned();
            if let Some(found) = found {
                return (frame, found);
            }
            assert!(
                Instant::now() < deadline,
                "no {role} {name:?}: {:?} {:?}",
                frame.accessibility_limitation,
                frame.accessibility
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Works the element `name` in `role`, and waits for the page to have
    /// been told `told`, all it was told so far.
    async fn work(
        &mut self,
        role: &str,
        name: &str,
        operation: waldo_protocol::AccessibilityOperation,
        told: &str,
    ) {
        let (frame, element) = self.element(role, name).await;
        if let waldo_protocol::AccessibilityOperation::Invoke { action } = &operation {
            assert!(element.actions.contains(action), "{element:?}");
        }
        let action = Action::Accessibility {
            element: element.handle,
            operation,
        };
        act(&mut self.client, &frame, vec![action]).await;
        let deadline = Instant::now() + FIXTURE_DEADLINE;
        loop {
            let current = query(&mut self.client, Some(DesktopSelector::Live {})).await;
            assert_eq!(current.focused_window.as_ref(), Some(&self.focused));
            let title = current
                .windows
                .iter()
                .find(|window| window.id == self.window)
                .and_then(|window| window.title.clone())
                .unwrap_or_default();
            // The browser puts its own name after the page's title.
            let heard = title
                .split(['-', '—'])
                .next()
                .unwrap_or_default()
                .trim_end();
            if heard == format!("Waldo order: {told}") {
                break;
            }
            assert!(Instant::now() < deadline, "{title:?}, awaiting {told:?}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

/// Reads the words of the page and chooses what it lets go or refuses, after the page has been told
/// `told`: a disabled option, an item whose menu closes on it, and an option
/// that the page takes out of a list that stays. Returns what the page has been
/// told by then.
async fn choose_what_leaves_or_is_disabled(page: &mut OrderPage, told: &str) -> String {
    let select = || waldo_protocol::AccessibilityOperation::Select {};
    let (frame, disabled) = page.element("list item", "Damson").await;
    let words = |node: &AccessibilityNode| node.text.as_deref() == Some("Orders leave on Monday.");
    assert!(
        frame.accessibility.iter().any(words),
        "{:?}",
        frame.accessibility
    );
    let action = Action::Accessibility {
        element: disabled.handle,
        operation: select(),
    };
    let error = refused(&mut page.client, &frame, action).await;
    assert_eq!(error.code, ErrorCode::UnsupportedCapability, "{error:?}");
    assert!(error.message.contains("disabled"), "{error:?}");

    let told = format!("{told}, wrap Ribbon");
    page.work("menu item", "Ribbon", select(), &told).await;

    let (frame, removed) = page.element("list item", "Voucher").await;
    let action = Action::Accessibility {
        element: removed.handle,
        operation: select(),
    };
    let result = send_act(&mut page.client, &frame, vec![action]).await;
    let receipt = &result.receipts[0];
    assert_eq!(receipt.status, ReceiptStatus::Indeterminate, "{receipt:?}");
    format!("{told}, without Voucher")
}

/// Chooses a tab, a tree item and a row that a page draws itself, after the
/// page has been told `told`.
async fn choose_what_the_page_draws(page: &mut OrderPage, told: &str) {
    let mut told = told.to_owned();
    for (role, name, heard) in [
        ("page tab", "Delivery", "tab Delivery"),
        ("tree item", "Archive", "treeitem Archive"),
        ("table row", "Courier", "row Courier"),
    ] {
        told = format!("{told}, {heard}");
        let select = waldo_protocol::AccessibilityOperation::Select {};
        page.work(role, name, select, &told).await;
    }
}

fn press() -> waldo_protocol::AccessibilityOperation {
    waldo_protocol::AccessibilityOperation::Invoke {
        action: "press".into(),
    }
}

#[tokio::test]
#[ignore = "requires Niri, Xvfb, AT-SPI, GTK 4 PyGObject, a Chromium browser and a systemd user manager"]
async fn a_chromium_page_is_read_and_worked_beside_the_focused_window() {
    let root = TestDirectory::new("wdchromium");
    let ambient =
        PrivateDesktop::start(&DesktopSpec::in_directory(root.0.join("ambient"))).unwrap();
    let socket = root.0.join("controller.sock");
    let _daemon = Process(daemon_command(&socket, &ambient).spawn().unwrap());
    let client = connect_daemon(&socket, "chromium-page").await;
    let browser = chromium(&ambient);
    let (mut page, _windows) = OrderPage::open(&root, &ambient, client, browser).await;

    let select = || waldo_protocol::AccessibilityOperation::Select {};
    page.work("button", "Place order", press(), "placed").await;
    page.work("list item", "Banana", select(), "placed, fruit Banana")
        .await;
    // Choosing it again would clear it, were the page asked to.
    page.work("list item", "Banana", select(), "placed, fruit Banana")
        .await;
    // A closed drop-down lists its options.
    page.work(
        "menu item",
        "Medium",
        select(),
        "placed, fruit Banana, size Medium",
    )
    .await;

    let told = "placed, fruit Banana, size Medium";
    let told = choose_what_leaves_or_is_disabled(&mut page, told).await;
    choose_what_the_page_draws(&mut page, &told).await;

    let (frame, field) = page.element("entry", "Name").await;
    let error = refused(&mut page.client, &frame, set_text(&field.handle, "Ada")).await;
    assert_eq!(error.code, ErrorCode::UnsupportedCapability, "{error:?}");
}

#[tokio::test]
#[ignore = "requires Niri, Xvfb, AT-SPI, GTK 4 PyGObject, Firefox and a systemd user manager"]
async fn a_firefox_page_is_read_and_worked_beside_the_focused_window() {
    let root = TestDirectory::new("wdfirefox");
    let ambient =
        PrivateDesktop::start(&DesktopSpec::in_directory(root.0.join("ambient"))).unwrap();
    let socket = root.0.join("controller.sock");
    let _daemon = Process(daemon_command(&socket, &ambient).spawn().unwrap());
    let client = connect_daemon(&socket, "firefox-page").await;
    let browser = firefox(&ambient);
    let (mut page, _windows) = OrderPage::open(&root, &ambient, client, browser).await;

    let select = || waldo_protocol::AccessibilityOperation::Select {};
    page.work("button", "Place order", press(), "placed").await;
    page.work("list item", "Banana", select(), "placed, fruit Banana")
        .await;
    page.work(
        "entry",
        "Name",
        waldo_protocol::AccessibilityOperation::SetText { text: "Ada".into() },
        "placed, fruit Banana, name Ada",
    )
    .await;
    let told = "placed, fruit Banana, name Ada";
    let told = choose_what_leaves_or_is_disabled(&mut page, told).await;
    choose_what_the_page_draws(&mut page, &told).await;
}

/// Fills in the login page `browser` opens, and works its address bar, each
/// in one Act: first on a page as quick as it comes, with nothing read of its
/// elements yet, and then on one whose script is busy with every key.
async fn a_login_page_is_filled_in(name: &str, browser: fn(&PrivateDesktop) -> Command) {
    use waldo_protocol::TextRoutePreference::Automatic;
    let mut page = LoginPage::open(name, browser, "").await;

    // The window fills the output, and the page nearly all of the window.
    let screen = page.desktop.outputs[0].logical_bounds;
    let click = |down: f64| Action::PointerClick {
        position: LogicalPoint {
            x: screen.width / 2.0,
            y: screen.height * down,
        },
        button: PointerButton::Primary,
        count: 1,
    };
    let (name_field, password_field) = (0.35, 0.75);
    let text = |text: &str| typed(text, Automatic);
    let slow = page_address("login.html", "?slow=150&leaves=6000&arrived");
    let all = || pressed(&["ctrl", "a"]);
    let acts = [
        // The empty fields have nothing for the keys to select.
        (
            vec![
                click(name_field),
                all(),
                text("alice"),
                pressed(&["Tab"]),
                all(),
                text("secret"),
                pressed(&["Return"]),
            ],
            "Waldo login: alice secret.",
        ),
        // The page goes on showing the focus in its password field while the
        // address bar has the keyboard.
        (
            vec![pressed(&["ctrl", "l"]), text(&slow), pressed(&["Return"])],
            "Waldo login: arrived",
        ),
        // The page may show nothing of the name before it was given all of it.
        (
            vec![
                click(name_field),
                text("someone@example.org"),
                pressed(&["Tab"]),
                text("hidden"),
                pressed(&["Return"]),
            ],
            "Waldo login: someone@example.org hidden.",
        ),
        // The password field has the focus, so the click shows nothing.
        (
            vec![
                click(password_field),
                pressed(&["ctrl", "a"]),
                text("changed"),
                pressed(&["shift", "Tab"]),
                text("carol"),
                pressed(&["Return"]),
            ],
            "Waldo login: carol changed.",
        ),
        // The key will take the focus to the password, long after the text is
        // sent. The page comes to the click after that, and then to the text.
        (
            vec![
                pressed(&["F8"]),
                click(name_field),
                text("ine"),
                pressed(&["Return"]),
            ],
            "Waldo login: caroline changed.",
        ),
    ];
    for (actions, title) in acts {
        page.act(actions).await;
        page.titled(title).await;
    }

    // Text that is an Act's first action follows the text of the last one.
    for action in [all(), text("al@x.org"), text("bb"), pressed(&["Return"])] {
        page.act(vec![action]).await;
    }
    page.titled("Waldo login: al@x.orgbb changed.").await;

    // Niri does not say where a tiled window smaller than its output is, and
    // the field that has the focus shows nothing of a click in it.
    let window = page.desktop.windows[0].id.clone();
    let operation = WindowOperation::SetSize {
        width: (screen.width * 0.6) as u32,
        height: (screen.height * 0.8) as u32,
    };
    page.act(vec![Action::Window {
        window_id: window,
        operation,
    }])
    .await;
    let click_in = |down: f64| Action::PointerClick {
        position: LogicalPoint {
            x: screen.width * 0.3,
            y: screen.height * 0.8 * down,
        },
        button: PointerButton::Primary,
        count: 1,
    };
    page.act(vec![
        click_in(name_field),
        all(),
        text("dora"),
        click_in(password_field),
        all(),
        text("moved"),
        pressed(&["Return"]),
    ])
    .await;
    page.titled("Waldo login: dora moved.").await;
    page.act(vec![
        click_in(password_field),
        text("on"),
        click_in(name_field),
        text("s"),
        click_in(name_field),
        text("x"),
        pressed(&["Return"]),
    ])
    .await;
    page.titled("Waldo login: dorasx movedon.").await;

    // Rich text takes text where the caret is, and keeps the rest of the
    // paragraph. What each of its paragraphs holds shows that a paste arrived.
    let note = page_address("note.html", "");
    page.act(vec![
        pressed(&["ctrl", "l"]),
        text(&note),
        pressed(&["Return"]),
    ])
    .await;
    page.titled("Waldo note: one, two.").await;
    page.act(vec![pressed(&["ctrl", "End"]), pressed(&["Left"])])
        .await;
    page.act(vec![text("XY")]).await;
    page.titled("Waldo note: one, twXYo.").await;
    let paste = |text: &str| typed(text, waldo_protocol::TextRoutePreference::ClipboardPaste);
    page.act(vec![paste("A😀\n\nB")]).await;
    page.titled("Waldo note: one, twXYA😀, Bo.").await;
    page.act(vec![all()]).await;
    page.act(vec![paste("last")]).await;
    page.titled("Waldo note: last.").await;

    let cards = page_address("cards.html", "");
    page.act(vec![
        pressed(&["ctrl", "l"]),
        text(&cards),
        pressed(&["Return"]),
    ])
    .await;
    page.titled("Waldo cards").await;
    every_card_says_what_it_is(&mut page).await;
}

/// Reads the elements of `cards.html`, which are more than are listed, and
/// clicks one by what it says it is.
async fn every_card_says_what_it_is(page: &mut LoginPage) {
    let deadline = Instant::now() + FIXTURE_DEADLINE;
    let (frame, cards) = loop {
        let frame = observe_elements(&mut page.client, &page.desktop, None).await;
        let cards: Vec<_> = frame
            .accessibility
            .iter()
            .filter(|node| {
                node.role == "section" && node.actions.iter().any(|name| name == "click")
            })
            .cloned()
            .collect();
        if cards.len() == 128 {
            break (frame, cards);
        }
        assert!(Instant::now() < deadline, "{} cards", cards.len());
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert_eq!(frame.accessibility.len(), 256);
    for (number, card) in cards.iter().enumerate() {
        let said = card.text.as_deref().unwrap_or_default();
        assert!(said.starts_with(&format!("Card {number}")), "{card:?}");
    }
    // Its button is named within it, though not what lies between the two.
    let first = &cards[0].children;
    let buttons = frame
        .accessibility
        .iter()
        .filter(|node| node.name.as_deref() == Some("Buy") && first.contains(&node.handle));
    assert_eq!(buttons.count(), 1, "{:?}", cards[0]);
    let click = Action::Accessibility {
        element: cards[99].handle.clone(),
        operation: waldo_protocol::AccessibilityOperation::Invoke {
            action: "click".into(),
        },
    };
    act(&mut page.client, &frame, vec![click]).await;
    page.titled("Waldo cards: 99").await;
}

/// Works the browser that `browser` starts from its first Act, with the
/// focus already in a field of the page and later already in the address bar.
async fn a_browser_is_worked_from_its_first_act(
    name: &str,
    browser: fn(&PrivateDesktop) -> Command,
) {
    use waldo_protocol::TextRoutePreference::Automatic;
    let text = |text: &str| typed(text, Automatic);
    let mut page = LoginPage::open(name, browser, "?focused").await;

    // The key does nothing, and the page is listed only once Waldo has asked.
    let first = page.send(vec![pressed(&["F8"]), text("stray")]).await;
    assert_eq!(first.receipts[0].status, ReceiptStatus::Executed);
    let refused = &first.receipts[1];
    assert_eq!(refused.status, ReceiptStatus::Failed, "{refused:?}");
    let code = refused.error.as_ref().map(|error| error.code);
    assert_eq!(code, Some(ErrorCode::WaitFailed), "{refused:?}");

    // What a refusal asks for next: the text as the first action. No route but
    // the clipboard's and the keyboard's takes these letters.
    page.act(vec![text("Zoë"), pressed(&["Return"])]).await;
    page.titled("Waldo login: Zoë .").await;
    // Where the keyboard has no such letter the text is pasted, which only a
    // field that gives its text can confirm, so the password goes without.
    page.act(vec![
        pressed(&["Tab"]),
        text("secret"),
        pressed(&["shift", "Tab"]),
        text("Çelik"),
        pressed(&["Return"]),
    ])
    .await;
    page.titled("Waldo login: Çelik secret.").await;

    // A new tab opens with the focus in its address bar, which the second of
    // these finds empty, and the third holding the address just entered.
    let arrived = page_address("login.html", "?arrived");
    page.act(vec![pressed(&["ctrl", "t"])]).await;
    page.act(vec![
        pressed(&["ctrl", "l"]),
        text(&arrived),
        pressed(&["Return"]),
    ])
    .await;
    page.titled("Waldo login: arrived").await;
    page.act(vec![pressed(&["ctrl", "l"])]).await;
    // The address bar would complete one that begins an address it was given.
    let login = page_address("login.html", "?slow=1");
    page.act(vec![
        pressed(&["ctrl", "l"]),
        text(&login),
        pressed(&["Return"]),
    ])
    .await;
    page.titled("Waldo login").await;
}

/// `login.html` open in a browser, alone on a private desktop.
struct LoginPage {
    client: ControllerClient,
    desktop: QueryResult,
    _browser: Process,
    _daemon: Process,
    _ambient: PrivateDesktop,
    _root: TestDirectory,
}

impl LoginPage {
    async fn open(name: &str, browser: fn(&PrivateDesktop) -> Command, query_part: &str) -> Self {
        let root = TestDirectory::new(name);
        let ambient =
            PrivateDesktop::start(&DesktopSpec::in_directory(root.0.join("ambient"))).unwrap();
        let socket = root.0.join("controller.sock");
        let daemon = Process(daemon_command(&socket, &ambient).spawn().unwrap());
        let mut client = connect_daemon(&socket, name).await;
        let browser = open_page(&ambient, browser(&ambient), "login.html", query_part);
        page_titled(&mut client, "Waldo login").await;
        let desktop = query(&mut client, Some(DesktopSelector::Live {})).await;
        Self {
            client,
            desktop,
            _browser: browser,
            _daemon: daemon,
            _ambient: ambient,
            _root: root,
        }
    }

    /// Sends `actions` in one Act, with no element of the window observed.
    async fn send(&mut self, actions: Vec<Action>) -> ActResult {
        let mut look = observe_output(&self.desktop, None);
        if let ClientMessage::Observe { request, .. } = &mut look {
            request.include_accessibility = false;
        }
        let reply = request_patiently(&mut self.client, look).await;
        let ServerMessage::Observed { observation, .. } = reply else {
            panic!("Observe failed: {reply:?}");
        };
        send_act(&mut self.client, &observation, actions).await
    }

    async fn act(&mut self, actions: Vec<Action>) {
        let action_count = actions.len();
        let result = self.send(actions).await;
        assert_executed(&result, action_count);
    }

    async fn titled(&mut self, title: &str) {
        page_titled(&mut self.client, title).await;
    }
}

/// Waits for a browser to show the page titled `title`, whose window's title
/// puts the browser's own name after it.
async fn page_titled(client: &mut ControllerClient, title: &str) {
    let deadline = Instant::now() + FIXTURE_DEADLINE;
    loop {
        let current = query(client, Some(DesktopSelector::Live {})).await;
        let shown = current.windows.iter().any(|window| {
            let window = window.title.as_deref().unwrap_or_default();
            window
                .strip_prefix(title)
                .is_some_and(|rest| rest.starts_with([' ', '-', '—']))
        });
        if shown {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "awaiting {title:?}: {:?}",
            current.windows
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Niri, Xvfb, AT-SPI, a Chromium browser and a systemd user manager"]
async fn a_login_page_in_chromium_and_its_address_bar_are_each_filled_in_by_one_act() {
    a_login_page_is_filled_in("wdchromelogin", chromium).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Niri, Xvfb, AT-SPI, Firefox and a systemd user manager"]
async fn a_login_page_in_firefox_and_its_address_bar_are_each_filled_in_by_one_act() {
    a_login_page_is_filled_in("wdfoxlogin", dark_firefox).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Niri, Xvfb, AT-SPI, a Chromium browser and a systemd user manager"]
async fn a_chromium_window_is_worked_from_its_first_act() {
    a_browser_is_worked_from_its_first_act("wdchromefirst", chromium).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Niri, Xvfb, AT-SPI, Firefox and a systemd user manager"]
async fn a_firefox_window_is_worked_from_its_first_act() {
    a_browser_is_worked_from_its_first_act("wdfoxfirst", firefox).await;
}
