//! `waldo launch` against a controller whose private desktops are fakes: the
//! command becomes the program, in the desktop's environment, and the
//! controller records that very process as launched there.

use std::{
    fs,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use tokio::sync::oneshot;
use waldo_action::UnavailableActionExecutor;
use waldo_niri::UnavailableInspector;
use waldo_protocol::{
    BackendCapability, ClientId, ClientMessage, DesktopSelector, LaunchEnvironment, ProtocolError,
    QueryRequest, RequestId, ServerMessage,
};
use waldo_screencopy::UnavailableCapturer;
use waldo_service::{
    ControllerService, DesktopBackends, PrivateDesktopHost, RunningPrivateDesktop, StoodUpDesktop,
};
use waldo_socket::ControllerClient;

fn no_backends() -> DesktopBackends {
    DesktopBackends {
        inspector: Arc::new(UnavailableInspector::new("launch test")),
        capturer: Arc::new(UnavailableCapturer),
        accessibility: None,
        accessibility_failure: None,
        executor: Arc::new(UnavailableActionExecutor),
    }
}

/// Hands out desktops that run nothing and remember what was launched.
struct RecordingHost(Arc<Mutex<Vec<u32>>>);

impl PrivateDesktopHost for RecordingHost {
    fn capability(&self) -> BackendCapability {
        BackendCapability {
            available: true,
            version: None,
            limitation: None,
        }
    }

    fn stand_up(&self) -> Result<StoodUpDesktop, ProtocolError> {
        Ok(StoodUpDesktop {
            backends: no_backends(),
            running: Box::new(RecordingDesktop(Arc::clone(&self.0))),
        })
    }
}

struct RecordingDesktop(Arc<Mutex<Vec<u32>>>);

impl RunningPrivateDesktop for RecordingDesktop {
    fn launch_environment(&self) -> LaunchEnvironment {
        LaunchEnvironment {
            set: [("WAYLAND_DISPLAY".into(), "/fake/wayland-1".into())].into(),
            unset: vec!["DISPLAY".into()],
        }
    }

    fn adopt_launched(&self, process: u32) -> std::io::Result<()> {
        self.0.lock().unwrap().push(process);
        Ok(())
    }

    fn end(self: Box<Self>) -> Option<String> {
        None
    }
}

fn test_socket(name: &str) -> PathBuf {
    std::env::temp_dir()
        .join(format!("waldo-cli-launch-{}-{name}", std::process::id()))
        .join("controller.sock")
}

#[tokio::test]
async fn launch_becomes_the_program_on_the_named_private_desktop() {
    let path = test_socket("program");
    let launched = Arc::new(Mutex::new(Vec::new()));
    let service = ControllerService::bind_with_desktops(
        &path,
        Duration::from_secs(30),
        no_backends(),
        Arc::new(RecordingHost(Arc::clone(&launched))),
    )
    .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let mut agent = ControllerClient::connect(&path, ClientId::new("agent").unwrap())
        .await
        .unwrap();
    let queried = agent
        .request(&ClientMessage::Query {
            request_id: RequestId::new(1),
            request: QueryRequest {
                include_windows: false,
                desktop: Some(DesktopSelector::Private),
            },
        })
        .await
        .unwrap();
    let ServerMessage::Queried { result, .. } = queried else {
        panic!("unexpected query response: {queried:?}");
    };

    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_waldo"))
        .arg("--socket")
        .arg(&path)
        .args(["launch", &result.desktop_id.get().to_string(), "--"])
        .args([
            "sh",
            "-c",
            r#"echo "$$ $WAYLAND_DISPLAY ${DISPLAY-unset} $1""#,
            "sh",
            "an argument",
        ])
        .env("DISPLAY", ":0")
        .output()
        .await
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let printed = String::from_utf8(output.stdout).unwrap();
    let recorded = launched.lock().unwrap().clone();
    assert_eq!(recorded.len(), 1);
    // The program's own process identifier is the one the controller
    // recorded, and it ran in the desktop's environment.
    assert_eq!(
        printed.trim_end(),
        format!("{} /fake/wayland-1 unset an argument", recorded[0])
    );

    // A desktop that is not served is refused, and nothing is run.
    let refused = tokio::process::Command::new(env!("CARGO_BIN_EXE_waldo"))
        .arg("--socket")
        .arg(&path)
        .args(["launch", "999", "--", "sh", "-c", "echo ran"])
        .output()
        .await
        .unwrap();
    assert!(!refused.status.success());
    let value: serde_json::Value = serde_json::from_slice(&refused.stdout).unwrap();
    assert_eq!(value["error"]["code"], "unknown_desktop", "{value}");

    drop(agent);
    shutdown_tx.send(()).unwrap();
    task.await.unwrap().unwrap();
    fs::remove_dir_all(path.parent().unwrap()).unwrap();
}
