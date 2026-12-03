//! A real private desktop whose compositor dies, seen through the
//! controller: the owner is told the desktop has ended, the controller
//! closes it, and the owner's next request is given a new desktop.
//!
//! The live desktop here is an unavailable inspector, so nothing reaches
//! the session the test runs in.

use std::{
    fs,
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use tokio::sync::oneshot;
use waldo_niri::{NiriInspector, UnavailableInspector};
use waldo_private_desktop::{DesktopSpec, PrivateDesktop, limitation};
use waldo_protocol::{
    BackendCapability, ClientId, ClientMessage, DesktopId, DesktopSelector, DesktopState,
    EndDesktopRequest, ErrorCode, ProtocolError, QueryRequest, RequestId, ServerMessage,
};
use waldo_service::{ControllerService, DesktopBackends, PrivateDesktopHost, StoodUpDesktop};
use waldo_socket::ControllerClient;

static NEXT: AtomicU64 = AtomicU64::new(1);

/// Stands real private desktops up, observed through their own Niri.
struct RealDesktops {
    root: PathBuf,
    started: Mutex<Vec<PathBuf>>,
}

impl PrivateDesktopHost for RealDesktops {
    fn capability(&self) -> BackendCapability {
        BackendCapability {
            available: true,
            version: None,
            limitation: None,
        }
    }

    fn stand_up(&self) -> Result<StoodUpDesktop, ProtocolError> {
        let directory = self
            .root
            .join(NEXT.fetch_add(1, Ordering::Relaxed).to_string());
        let desktop = PrivateDesktop::start(&DesktopSpec::in_directory(&directory))
            .map_err(|error| ProtocolError::internal(error.to_string()))?;
        self.started.lock().unwrap().push(directory);
        Ok(StoodUpDesktop {
            backends: DesktopBackends::inspection_only(Arc::new(NiriInspector::new(
                desktop.endpoints().clone(),
            ))),
            running: Box::new(desktop),
        })
    }
}

async fn query_private(client: &mut ControllerClient) -> Result<DesktopId, ProtocolError> {
    let response = client
        .request(&ClientMessage::Query {
            request_id: RequestId::new(2),
            request: QueryRequest {
                include_windows: false,
                desktop: Some(DesktopSelector::Private),
            },
        })
        .await
        .unwrap();
    match response {
        ServerMessage::Queried { result, .. } => Ok(result.desktop_id),
        ServerMessage::Error { error, .. } => Err(error),
        other => panic!("unexpected query response: {other:?}"),
    }
}

async fn private_desktops(client: &mut ControllerClient) -> Vec<DesktopState> {
    match client
        .request(&ClientMessage::ListDesktops {
            request_id: RequestId::new(3),
        })
        .await
        .unwrap()
    {
        ServerMessage::Desktops { desktops, .. } => desktops,
        other => panic!("unexpected list response: {other:?}"),
    }
}

/// Kills the compositor started in `directory`, and nothing else.
fn kill_compositor(directory: &Path) {
    let config = directory.join("niri.kdl");
    let mut killed = 0;
    for entry in fs::read_dir("/proc").unwrap().filter_map(Result::ok) {
        let Ok(command_line) = fs::read(entry.path().join("cmdline")) else {
            continue;
        };
        let arguments: Vec<&[u8]> = command_line.split(|byte| *byte == 0).collect();
        if arguments.first() == Some(&b"niri".as_slice())
            && arguments.contains(&config.as_os_str().as_encoded_bytes())
        {
            let status = Command::new("kill")
                .arg("-KILL")
                .arg(entry.file_name())
                .status()
                .unwrap();
            assert!(status.success());
            killed += 1;
        }
    }
    assert_eq!(killed, 1, "the desktop's compositor was not found");
}

#[tokio::test]
async fn a_desktop_whose_compositor_died_is_closed_and_its_owner_given_a_new_one() {
    if let Some(reason) = limitation() {
        eprintln!("private desktops unavailable: {reason}");
        return;
    }
    let directory = std::env::temp_dir().join(format!(
        "waldo-dead-compositor-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&directory)
        .unwrap();
    let root = directory.join("desktops");
    fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
    let host = Arc::new(RealDesktops {
        root,
        started: Mutex::new(Vec::new()),
    });
    let socket = directory.join("controller.sock");
    let service = ControllerService::bind_with_desktops(
        &socket,
        Duration::from_secs(30),
        DesktopBackends::inspection_only(Arc::new(UnavailableInspector::new(
            "this test reaches no live session",
        ))),
        Arc::clone(&host) as Arc<dyn PrivateDesktopHost>,
    )
    .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(service.run_until(async {
        let _ = shutdown_rx.await;
    }));
    let mut owner = ControllerClient::connect(&socket, ClientId::new("test-owner").unwrap())
        .await
        .unwrap();

    let first = query_private(&mut owner).await.unwrap();
    let first_directory = host.started.lock().unwrap()[0].clone();
    kill_compositor(&first_directory);

    // Until the controller has closed it, the owner's desktop is refused
    // as ended, and the refusal says to try again. A request that reaches
    // the desktop before its compositor's exit has been seen fails at the
    // backend, also retryable.
    let deadline = Instant::now() + Duration::from_secs(5);
    let refused = loop {
        assert!(Instant::now() < deadline, "the dead compositor went unseen");
        match query_private(&mut owner).await {
            Ok(desktop) => assert_eq!(desktop, first, "a new desktop was stood up too soon"),
            Err(error) if error.code == ErrorCode::BackendFailure => assert!(error.retryable),
            Err(error) => break error,
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(refused.code, ErrorCode::UnknownDesktop);
    assert!(refused.retryable);
    assert_eq!(
        refused.message,
        format!("your private desktop {} has ended", first.get())
    );

    // The controller calls it ended within its half-minute sweep, and
    // ends what was left of it: it forgets the desktop first, then ends
    // its processes and removes its directory.
    let deadline = Instant::now() + Duration::from_secs(40);
    while private_desktops(&mut owner)
        .await
        .iter()
        .any(|desktop| desktop.id == first)
        || first_directory.exists()
    {
        assert!(
            Instant::now() < deadline,
            "the dead desktop was never closed"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    // The owner's next request is given a new, empty desktop of its own.
    let second = query_private(&mut owner).await.unwrap();
    assert_ne!(second, first);
    let listed = private_desktops(&mut owner).await;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, second);
    assert_eq!(listed[0].owner, Some(owner.connection_id()));

    let ended = owner
        .request(&ClientMessage::EndDesktop {
            request_id: RequestId::new(4),
            request: EndDesktopRequest { desktop_id: second },
        })
        .await
        .unwrap();
    assert!(
        matches!(
            ended,
            ServerMessage::DesktopEnded { ref result, .. } if result.cleanup_limitation.is_none()
        ),
        "{ended:?}"
    );
    drop(owner);
    shutdown_tx.send(()).unwrap();
    task.await.unwrap().unwrap();
    fs::remove_dir_all(&directory).unwrap();
}
