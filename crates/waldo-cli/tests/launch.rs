//! `waldo launch` against a controller whose private desktops are fakes: the
//! command becomes the program, in the desktop's environment, and the
//! controller records that very process as launched there.

use std::{
    fs,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use tokio::sync::oneshot;
use waldo_action::UnavailableActionExecutor;
use waldo_niri::UnavailableInspector;
use waldo_protocol::{
    BackendCapability, ClientId, ClientMessage, DesktopId, DesktopSelector, LaunchEnvironment,
    ProtocolError, QueryRequest, RequestId, ServerMessage,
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
type Launches = Arc<Mutex<Vec<(usize, u32)>>>;

struct RecordingHost {
    count: AtomicUsize,
    launches: Launches,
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
        Ok(StoodUpDesktop {
            backends: no_backends(),
            running: Box::new(RecordingDesktop {
                number: self.count.fetch_add(1, Ordering::Relaxed) + 1,
                launches: Arc::clone(&self.launches),
            }),
        })
    }
}

struct RecordingDesktop {
    number: usize,
    launches: Launches,
}

impl RunningPrivateDesktop for RecordingDesktop {
    fn launch_environment(&self) -> LaunchEnvironment {
        LaunchEnvironment {
            set: [(
                "WAYLAND_DISPLAY".into(),
                format!("/fake/wayland-{}", self.number),
            )]
            .into(),
            unset: vec!["DISPLAY".into()],
        }
    }

    fn adopt_launched(&self, process: u32) -> std::io::Result<()> {
        self.launches.lock().unwrap().push((self.number, process));
        Ok(())
    }

    fn end(self: Box<Self>) -> Option<String> {
        None
    }
}

fn test_socket(name: &str) -> PathBuf {
    std::env::temp_dir()
        .join(format!("wcl-{}-{name}", std::process::id()))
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
        Arc::new(RecordingHost {
            count: AtomicUsize::new(0),
            launches: Arc::clone(&launched),
        }),
    )
    .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let mut first = ControllerClient::connect(&path, ClientId::new("first").unwrap())
        .await
        .unwrap();
    let mut second = ControllerClient::connect(&path, ClientId::new("second").unwrap())
        .await
        .unwrap();
    let ask = ClientMessage::Query {
        request_id: RequestId::new(1),
        request: QueryRequest {
            include_windows: false,
            desktop: Some(DesktopSelector::Private {}),
        },
    };
    let ServerMessage::Queried {
        result: first_desktop,
        ..
    } = first.request(&ask).await.unwrap()
    else {
        panic!("first Query failed");
    };
    let ServerMessage::Queried { result, .. } = second.request(&ask).await.unwrap() else {
        panic!("second Query failed");
    };
    assert_ne!(result.desktop_id, first_desktop.desktop_id);

    // An operator may type the desktop's code in capitals; it is the same code.
    let typed = result.desktop_id.to_string().to_uppercase();
    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_waldo"))
        .arg("--socket")
        .arg(&path)
        .args(["launch", &typed, "--"])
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
    let [(desktop, process)] = recorded.as_slice() else {
        panic!("expected one launch: {recorded:?}")
    };
    assert_eq!(*desktop, 2);
    // The program's own process identifier is the one the controller
    // recorded, and it ran in the desktop's environment.
    assert_eq!(
        printed.trim_end(),
        format!("{process} /fake/wayland-2 unset an argument")
    );

    // A desktop that is not served is refused, and nothing is run.
    let unserved = (0..DesktopId::CODES)
        .filter_map(DesktopId::from_index)
        .find(|code| *code != result.desktop_id && *code != first_desktop.desktop_id)
        .unwrap()
        .to_string();
    let refused = tokio::process::Command::new(env!("CARGO_BIN_EXE_waldo"))
        .arg("--socket")
        .arg(&path)
        .args(["launch", &unserved, "--", "sh", "-c", "echo ran"])
        .output()
        .await
        .unwrap();
    assert!(!refused.status.success());
    let value: serde_json::Value = serde_json::from_slice(&refused.stdout).unwrap();
    assert_eq!(value["error"]["code"], "unknown_desktop", "{value}");

    // Something that is no desktop code at all is refused before the
    // controller is asked, with the shape a code takes.
    let malformed = tokio::process::Command::new(env!("CARGO_BIN_EXE_waldo"))
        .arg("--socket")
        .arg(&path)
        .args(["launch", "999", "--", "sh", "-c", "echo ran"])
        .output()
        .await
        .unwrap();
    assert!(!malformed.status.success());
    assert!(malformed.stdout.is_empty());
    let message = String::from_utf8_lossy(&malformed.stderr);
    assert!(message.contains("rampant-badger"), "{message}");

    drop((first, second));
    shutdown_tx.send(()).unwrap();
    task.await.unwrap().unwrap();
    fs::remove_dir_all(path.parent().unwrap()).unwrap();
}
