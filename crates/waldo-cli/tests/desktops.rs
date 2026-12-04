//! The CLI's work with private desktops, run as the `waldo` binary against a
//! controller whose private desktops are fakes. Each invocation is a
//! connection of its own, as it is for the operator.

use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use serde_json::Value;
use tokio::sync::oneshot;
use waldo_action::UnavailableActionExecutor;
use waldo_niri::{NiriSnapshot, SessionInspector};
use waldo_protocol::{
    BackendCapability, LaunchEnvironment, LogicalPoint, LogicalRect, OutputId, OutputState,
    OutputTransform, ProtocolError,
};
use waldo_screencopy::{Capture, CaptureError, ScreenCapturer};
use waldo_service::{
    ControllerService, DesktopBackends, PrivateDesktopHost, RunningPrivateDesktop, StoodUpDesktop,
};

/// A desktop with one focused output under the given name.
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
        Ok(snapshot)
    }
}

/// Captures a fixed frame whose bytes name the output.
struct NamedFrames(String);

impl ScreenCapturer for NamedFrames {
    fn available(&self) -> bool {
        true
    }

    fn capture_output(&self, output_name: &str) -> Result<Capture, CaptureError> {
        if output_name != self.0 {
            return Err(CaptureError::OutputMissing(output_name.into()));
        }
        Ok(Capture {
            png: format!("frame of {output_name}").into_bytes(),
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

fn backends(output: &str) -> DesktopBackends {
    DesktopBackends {
        inspector: Arc::new(OneOutput(output.into())),
        capturer: Arc::new(NamedFrames(output.into())),
        accessibility: None,
        accessibility_failure: None,
        executor: Arc::new(UnavailableActionExecutor),
    }
}

struct RecordingHost {
    created: AtomicU64,
    ended: Arc<Mutex<Vec<String>>>,
}

impl PrivateDesktopHost for RecordingHost {
    fn capability(&self) -> BackendCapability {
        BackendCapability {
            available: true,
            version: None,
            limitation: None,
        }
    }

    fn stand_up(&self) -> Result<StoodUpDesktop, ProtocolError> {
        let number = self.created.fetch_add(1, Ordering::SeqCst) + 1;
        let output = format!("PRIVATE-{number}");
        Ok(StoodUpDesktop {
            backends: backends(&output),
            running: Box::new(RecordedDesktop {
                output,
                ended: Arc::clone(&self.ended),
            }),
        })
    }
}

struct RecordedDesktop {
    output: String,
    ended: Arc<Mutex<Vec<String>>>,
}

impl RunningPrivateDesktop for RecordedDesktop {
    fn launch_environment(&self) -> LaunchEnvironment {
        LaunchEnvironment::default()
    }

    fn adopt_launched(&self, _process: u32) -> std::io::Result<()> {
        Ok(())
    }

    fn end(self: Box<Self>) -> Option<String> {
        self.ended.lock().unwrap().push(self.output.clone());
        (self.output == "PRIVATE-1").then(|| "process remains".into())
    }
}

fn scratch(name: &str) -> PathBuf {
    let directory = std::env::temp_dir().join(format!("wcd-{}-{name}", std::process::id()));
    fs::create_dir_all(&directory).unwrap();
    directory
}

/// Runs `waldo` with the given arguments, and returns its exit success and
/// printed JSON.
async fn waldo(socket: &Path, arguments: &[&str]) -> (bool, Value) {
    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_waldo"))
        .arg("--socket")
        .arg(socket)
        .args(arguments)
        .output()
        .await
        .unwrap();
    let printed = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("{error}: {output:?}"));
    (output.status.success(), printed)
}

fn private_ids(listed: &Value) -> Vec<String> {
    listed["desktops"]
        .as_array()
        .unwrap()
        .iter()
        .map(|desktop| desktop["id"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn the_operator_lists_works_on_screenshots_and_ends_private_desktops() {
    let directory = scratch("journey");
    // The controller makes its own private directory for the socket.
    let socket = directory.join("controller").join("controller.sock");
    let ended = Arc::new(Mutex::new(Vec::new()));
    let service = ControllerService::bind_with_desktops(
        &socket,
        Duration::from_secs(30),
        backends("LIVE-1"),
        Arc::new(RecordingHost {
            created: AtomicU64::new(0),
            ended: Arc::clone(&ended),
        }),
    )
    .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let observe = directory.join("observe.json");
    fs::write(
        &observe,
        r#"{"source":{"type":"output","output_id":"PRIVATE-1"},"include_accessibility":false}"#,
    )
    .unwrap();

    // Refused invocations leave the private desktop inventory empty.
    let batch = directory.join("act.json");
    fs::write(
        &batch,
        r#"{"observation_id":1,"actions":[],"verification":[]}"#,
    )
    .unwrap();
    let raw_query = directory.join("raw-query.json");
    fs::write(
        &raw_query,
        r#"{"type":"query","request_id":2,"request":{"include_windows":false}}"#,
    )
    .unwrap();
    let raw = directory.join("raw-observe.json");
    fs::write(
        &raw,
        r#"{"type":"observe","request_id":2,"request":{"source":{"type":"output","output_id":"PRIVATE-1"},"include_accessibility":false}}"#,
    )
    .unwrap();
    for arguments in [
        vec!["query"],
        vec!["observe", observe.to_str().unwrap()],
        vec![
            "act",
            batch.to_str().unwrap(),
            "--observe",
            observe.to_str().unwrap(),
        ],
        vec!["send", raw.to_str().unwrap()],
        vec!["send", raw_query.to_str().unwrap()],
    ] {
        let (ok, refused) = waldo(&socket, &arguments).await;
        assert!(!ok, "{arguments:?} was sent: {refused}");
        assert_eq!(refused["error"]["code"], "invalid_request", "{refused}");
    }
    let (ok, listed) = waldo(&socket, &["desktops"]).await;
    assert!(ok, "{listed}");
    assert_eq!(listed["type"], "desktops");
    assert!(private_ids(&listed).is_empty());

    // Naming the live desktop reaches it, and stands nothing up either.
    let (ok, queried) = waldo(&socket, &["--desktop", "live", "query"]).await;
    assert!(ok, "{queried}");
    assert_eq!(queried["result"]["outputs"][0]["id"], "LIVE-1");
    let (_, listed) = waldo(&socket, &["desktops"]).await;
    assert!(private_ids(&listed).is_empty());

    // Asking for a private desktop stands one up, and it outlives the
    // invocation that asked.
    let (ok, queried) = waldo(&socket, &["--desktop", "private", "query"]).await;
    assert!(ok, "{queried}");
    let desktop_id = queried["result"]["desktop_id"].as_str().unwrap().to_owned();
    assert_eq!(queried["result"]["outputs"][0]["id"], "PRIVATE-1");
    let (_, listed) = waldo(&socket, &["desktops"]).await;
    assert_eq!(private_ids(&listed), [desktop_id.as_str()]);
    let owner = &listed["desktops"][0]["owner"];
    assert!(owner.is_u64(), "{listed}");

    // Repeated invocations naming it keep working on it, in whichever
    // letter case the operator types its code.
    let named = desktop_id.clone();
    for typed in [named.clone(), named.to_uppercase()] {
        let (ok, observed) = waldo(
            &socket,
            &["--desktop", &typed, "observe", observe.to_str().unwrap()],
        )
        .await;
        assert!(ok, "{observed}");
        assert_eq!(observed["observation"]["desktop_id"], desktop_id);
    }
    let (_, listed) = waldo(&socket, &["desktops"]).await;
    assert_eq!(private_ids(&listed), [desktop_id.as_str()]);

    let (ok, queried) = waldo(&socket, &["--desktop", "private", "query"]).await;
    assert!(ok, "{queried}");
    let second = queried["result"]["desktop_id"].as_str().unwrap().to_owned();
    assert_ne!(desktop_id, second);
    let second_named = second.clone();

    // Select the second desktop for the screenshot while both are served.
    let screenshot = directory.join("private.png");
    let (ok, saved) = waldo(
        &socket,
        &["screenshot", &second_named, screenshot.to_str().unwrap()],
    )
    .await;
    assert!(ok, "{saved}");
    assert_eq!(saved["type"], "screenshot_saved");
    assert_eq!(saved["output_id"], "PRIVATE-2");
    assert_eq!(fs::read(&screenshot).unwrap(), b"frame of PRIVATE-2");
    assert_eq!(
        fs::metadata(&screenshot).unwrap().permissions().mode() & 0o777,
        0o600
    );

    // The second desktop can end while the first is still served.
    let (ok, ended_result) = waldo(&socket, &["end-desktop", &second_named]).await;
    assert!(ok, "{ended_result}");
    assert_eq!(ended_result["type"], "desktop_ended");
    assert_eq!(ended_result["result"]["desktop_id"], second);
    assert_eq!(*ended.lock().unwrap(), ["PRIVATE-2"]);
    let (_, listed) = waldo(&socket, &["desktops"]).await;
    assert_eq!(private_ids(&listed), [desktop_id.as_str()]);
    let (ok, refused) = waldo(
        &socket,
        &[
            "screenshot",
            &second_named,
            directory.join("gone.png").to_str().unwrap(),
        ],
    )
    .await;
    assert!(!ok);
    assert_eq!(refused["error"]["code"], "unknown_desktop");
    assert!(!directory.join("gone.png").exists());

    let (ok, ended_result) = waldo(&socket, &["end-desktop", &named]).await;
    assert!(!ok, "{ended_result}");
    assert_eq!(ended_result["type"], "desktop_ended");
    assert_eq!(ended_result["result"]["desktop_id"], desktop_id);
    assert_eq!(
        ended_result["result"]["cleanup_limitation"],
        "process remains"
    );

    shutdown_tx.send(()).unwrap();
    task.await.unwrap().unwrap();
    assert_eq!(*ended.lock().unwrap(), ["PRIVATE-2", "PRIVATE-1"]);
    fs::remove_dir_all(directory).unwrap();
}

struct HeadlessInspector(Arc<AtomicU64>);

impl SessionInspector for HeadlessInspector {
    fn inspect(&self, _include_windows: bool) -> Result<NiriSnapshot, waldo_niri::InspectionError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Err(waldo_niri::InspectionError::NiriSocketUnknown)
    }
}

#[tokio::test]
async fn a_saved_act_replays_frame_waits_and_verification_against_fresh_grounding() {
    let directory = scratch("act-replay");
    let socket = directory.join("controller").join("controller.sock");
    let service = ControllerService::bind_with_all_backends(
        &socket,
        Duration::from_secs(30),
        Arc::new(OneOutput("LIVE-1".into())),
        Arc::new(NamedFrames("LIVE-1".into())),
        Arc::new(UnavailableActionExecutor),
    )
    .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let observe = directory.join("observe.json");
    fs::write(
        &observe,
        r#"{"source":{"type":"output","output_id":"LIVE-1"},"include_accessibility":false}"#,
    )
    .unwrap();
    let act = directory.join("act.json");
    let arguments = [
        "--desktop",
        "live",
        "act",
        act.to_str().unwrap(),
        "--observe",
        observe.to_str().unwrap(),
    ];
    for saved_id in [0, 85] {
        let predicate = serde_json::json!({"type": "frame_changed", "from": saved_id});
        let document = serde_json::json!({
            "observation_id": saved_id,
            "actions": [{"type": "wait", "predicate": predicate, "timeout_ms": 0}],
            "verification": [predicate],
        });
        fs::write(&act, document.to_string()).unwrap();
        let (_, replayed) = waldo(&socket, &arguments).await;
        assert_eq!(replayed["type"], "acted", "{replayed}");
        assert_eq!(
            replayed["result"]["stop_reason"], "wait_failed",
            "{replayed}"
        );
        assert_eq!(replayed["result"]["receipts"][0]["predicate_result"], false);
        assert_eq!(
            replayed["result"]["verification"],
            serde_json::json!([false])
        );
    }

    shutdown_tx.send(()).unwrap();
    task.await.unwrap().unwrap();
    fs::remove_dir_all(directory).unwrap();
}

#[tokio::test]
async fn a_saved_act_with_unreplayable_frame_references_starts_no_desktop() {
    let directory = scratch("invalid-act-replay");
    let socket = directory.join("controller").join("controller.sock");
    let host = Arc::new(RecordingHost {
        created: AtomicU64::new(0),
        ended: Arc::new(Mutex::new(Vec::new())),
    });
    let service = ControllerService::bind_with_desktops(
        &socket,
        Duration::from_secs(30),
        backends("LIVE-1"),
        host.clone(),
    )
    .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let observe = directory.join("observe.json");
    fs::write(
        &observe,
        r#"{"source":{"type":"output","output_id":"PRIVATE-1"},"include_accessibility":false}"#,
    )
    .unwrap();
    let act = directory.join("act.json");
    let arguments = [
        "--desktop",
        "private",
        "act",
        act.to_str().unwrap(),
        "--observe",
        observe.to_str().unwrap(),
    ];
    let unmatched = serde_json::json!({"type": "frame_changed", "from": 1});
    for (actions, verification) in [
        (
            vec![serde_json::json!({"type": "wait", "predicate": unmatched, "timeout_ms": 0})],
            Vec::new(),
        ),
        (Vec::new(), vec![unmatched]),
    ] {
        let document = serde_json::json!({
            "observation_id": 85,
            "actions": actions,
            "verification": verification,
        });
        fs::write(&act, document.to_string()).unwrap();
        let (ok, refused) = waldo(&socket, &arguments).await;
        assert!(!ok, "{refused}");
        assert_eq!(refused["error"]["code"], "stale_observation", "{refused}");
        assert_eq!(host.created.load(Ordering::SeqCst), 0);
    }

    shutdown_tx.send(()).unwrap();
    task.await.unwrap().unwrap();
    fs::remove_dir_all(directory).unwrap();
}

#[tokio::test]
async fn desktop_inventory_does_not_inspect_the_live_desktop() {
    let directory = scratch("headless");
    let socket = directory.join("controller").join("controller.sock");
    let live_inspections = Arc::new(AtomicU64::new(0));
    let service = ControllerService::bind_with_desktops(
        &socket,
        Duration::from_secs(30),
        DesktopBackends::inspection_only(Arc::new(HeadlessInspector(Arc::clone(
            &live_inspections,
        )))),
        Arc::new(RecordingHost {
            created: AtomicU64::new(0),
            ended: Arc::new(Mutex::new(Vec::new())),
        }),
    )
    .unwrap();
    let startup_inspections = live_inspections.load(Ordering::SeqCst);
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));

    let (ok, empty) = waldo(&socket, &["desktops"]).await;
    assert!(ok, "{empty}");
    assert!(private_ids(&empty).is_empty());
    let (ok, opened) = waldo(&socket, &["--desktop", "private", "query"]).await;
    assert!(ok, "{opened}");
    let (ok, listed) = waldo(&socket, &["desktops"]).await;
    assert!(ok, "{listed}");
    assert_eq!(
        private_ids(&listed),
        [opened["result"]["desktop_id"].as_str().unwrap()]
    );
    assert_eq!(live_inspections.load(Ordering::SeqCst), startup_inspections);

    shutdown_tx.send(()).unwrap();
    task.await.unwrap().unwrap();
    fs::remove_dir_all(directory).unwrap();
}

#[tokio::test]
async fn a_desktop_option_that_names_no_desktop_is_refused_before_connecting() {
    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_waldo"))
        .args([
            "--socket",
            "/nonexistent/controller.sock",
            "--desktop",
            "mine",
            "query",
        ])
        .output()
        .await
        .unwrap();

    assert!(!output.status.success());
    let message = String::from_utf8(output.stderr).unwrap();
    assert!(
        message.contains("expected live, private or a desktop identifier"),
        "{message}"
    );
}
