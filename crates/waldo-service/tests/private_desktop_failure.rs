//! A real private desktop whose compositor dies, seen through the
//! controller: the owner is told the desktop has ended, the controller
//! closes it, and the owner's next request is given a new desktop.
//!
//! The live desktop here is an unavailable inspector, so nothing reaches
//! the session the test runs in.

use std::{
    fs,
    os::unix::{fs::DirBuilderExt, net::UnixListener},
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use tokio::sync::oneshot;
use waldo_action::{ActionExecution, ActionExecutionFailure, ActionExecutor};
use waldo_controller::ExecutionToken;
use waldo_niri::{NiriInspector, UnavailableInspector};
use waldo_private_desktop::{DesktopSpec, PrivateDesktop};
use waldo_protocol::{
    ActRequest, Action, BackendCapability, ClientId, ClientMessage, DesktopSelector, DesktopState,
    EndDesktopRequest, ErrorCode, ObserveRequest, ProtocolError, QueryRequest, QueryResult,
    RequestId, ServerMessage, SourceSelector,
};
use waldo_screencopy::Screencopy;
use waldo_service::{ControllerService, DesktopBackends, PrivateDesktopHost, StoodUpDesktop};
use waldo_socket::ControllerClient;

#[path = "common/retrying.rs"]
mod retrying;
use retrying::request_retrying;
#[path = "common/x11_files.rs"]
mod x11_files;
use x11_files::X11File;

static NEXT: AtomicU64 = AtomicU64::new(1);

struct TestDirectory(PathBuf);

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Stands real private desktops up, observed through their own Niri.
struct RealDesktops {
    root: PathBuf,
    started: Mutex<Vec<Arc<ReleaseRecord>>>,
}

struct ReleaseRecord {
    directory: PathBuf,
    releases: AtomicUsize,
    x11_files: Vec<X11File>,
}

impl ActionExecutor for ReleaseRecord {
    fn execute(
        &self,
        _action: &Action,
        _cancellation: &ExecutionToken,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        unreachable!("an empty batch takes a lease without issuing input");
    }

    fn release_all(&self) -> Option<String> {
        assert!(self.directory.is_dir(), "desktop ended before its lease");
        self.releases.fetch_add(1, Ordering::SeqCst);
        None
    }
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
        let record = Arc::new(ReleaseRecord {
            directory,
            releases: AtomicUsize::new(0),
            x11_files: X11File::for_desktop(desktop.endpoints()),
        });
        self.started.lock().unwrap().push(Arc::clone(&record));
        let endpoints = desktop.endpoints().clone();
        let mut backends =
            DesktopBackends::inspection_only(Arc::new(NiriInspector::new(endpoints.clone())));
        backends.capturer = Arc::new(Screencopy::new(endpoints));
        backends.executor = record;
        Ok(StoodUpDesktop {
            backends,
            running: Box::new(desktop),
        })
    }
}

fn private_query() -> ClientMessage {
    ClientMessage::Query {
        request_id: RequestId::new(2),
        request: QueryRequest {
            include_windows: true,
            desktop: Some(DesktopSelector::Private {}),
        },
    }
}

async fn query_private(client: &mut ControllerClient) -> Result<Box<QueryResult>, ProtocolError> {
    match client.request(&private_query()).await.unwrap() {
        ServerMessage::Queried { result, .. } => Ok(result),
        ServerMessage::Error { error, .. } => Err(error),
        other => panic!("unexpected query response: {other:?}"),
    }
}

/// [`query_private`], asked again while the backend is slow to answer.
async fn answered_private(client: &mut ControllerClient) -> Box<QueryResult> {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match query_private(client).await {
            Ok(result) => return result,
            Err(error) => assert!(
                error.code == ErrorCode::BackendFailure
                    && error.retryable
                    && Instant::now() < deadline,
                "{error:?}"
            ),
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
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

/// An X server that took a dead desktop's display before the desktop was
/// closed, as an Xvfb choosing its own display does: it goes by the socket,
/// whatever the lock says, and leaves the lock alone.
struct OtherServer {
    socket: X11File,
    lock: PathBuf,
    _listener: UnixListener,
}

impl OtherServer {
    /// Nothing where the desktop had no X11 display, or where a real server
    /// was quicker to take it.
    fn take_display(files: &[X11File]) -> Option<Self> {
        let [socket, lock] = files else {
            return None;
        };
        if !socket.remains() {
            return None;
        }
        fs::remove_file(&socket.path).unwrap();
        let listener = UnixListener::bind(&socket.path).ok()?;
        Some(Self {
            socket: X11File::at(socket.path.clone()),
            lock: lock.path.clone(),
            _listener: listener,
        })
    }
}

impl Drop for OtherServer {
    fn drop(&mut self) {
        if self.socket.remains() {
            let _ = fs::remove_file(&self.socket.path);
        }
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
#[ignore = "requires Niri, Xvfb, AT-SPI and a systemd user manager"]
async fn a_desktop_whose_compositor_died_is_closed_and_its_owner_given_a_new_one() {
    let directory = std::env::temp_dir().join(format!(
        "wdc-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&directory)
        .unwrap();
    let directory = TestDirectory(directory);
    let host = Arc::new(RealDesktops {
        root: directory.0.clone(),
        started: Mutex::new(Vec::new()),
    });
    let socket = directory.0.join("controller.sock");
    let service = ControllerService::bind_with_desktops(
        &socket,
        // Let the desktop sweep end the lease before the lease's own idle timer.
        Duration::from_secs(180),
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

    let ServerMessage::Queried {
        result: desktop, ..
    } = request_retrying(&mut owner, &private_query()).await
    else {
        panic!("the private desktop did not answer");
    };
    let first = desktop.desktop_id;
    let observation = request_retrying(
        &mut owner,
        &ClientMessage::Observe {
            request_id: RequestId::new(5),
            request: ObserveRequest {
                source: SourceSelector::Output {
                    output_id: desktop.outputs[0].id.clone(),
                },
                continue_from: None,
                include_accessibility: false,
                accessibility_window: None,
                desktop: Some(DesktopSelector::Private {}),
            },
        },
    )
    .await;
    let ServerMessage::Observed { observation, .. } = observation else {
        panic!("private observation failed: {observation:?}");
    };
    let acted = owner
        .request(&ClientMessage::Act {
            request_id: RequestId::new(6),
            request: ActRequest {
                observation_id: observation.id,
                actions: vec![],
                verification: vec![],
            },
        })
        .await
        .unwrap();
    let ServerMessage::Acted { result, .. } = acted else {
        panic!("Act did not take a lease: {acted:?}");
    };
    assert_eq!(
        answered_private(&mut owner).await.driving_session,
        Some(result.driving_session)
    );

    let record = Arc::clone(&host.started.lock().unwrap()[0]);
    kill_compositor(&record.directory);
    let other_server = OtherServer::take_display(&record.x11_files);

    // Until the controller has closed it, the owner's desktop is refused
    // as ended, and the refusal says to try again. A request that reaches
    // the desktop before its compositor's exit has been seen fails at the
    // backend, also retryable.
    let deadline = Instant::now() + Duration::from_secs(30);
    let refused = loop {
        assert!(Instant::now() < deadline, "the dead compositor went unseen");
        match query_private(&mut owner).await {
            Ok(desktop) => assert_eq!(
                desktop.desktop_id, first,
                "a new desktop was stood up too soon"
            ),
            Err(error) if error.code == ErrorCode::BackendFailure => assert!(error.retryable),
            Err(error) => break error,
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(refused.code, ErrorCode::UnknownDesktop);
    assert!(refused.retryable);
    assert!(
        refused.message.contains(&first.to_string()) && refused.message.contains("stopped running"),
        "{}",
        refused.message
    );

    // Allow for the sweep's 30-second cadence plus time to end the lease
    // and tear down the runtime.
    let deadline = Instant::now() + Duration::from_secs(60);
    while private_desktops(&mut owner)
        .await
        .iter()
        .any(|desktop| desktop.id == first)
        || record.directory.exists()
        || record.x11_files.iter().any(X11File::remains)
    {
        assert!(
            Instant::now() < deadline,
            "the dead desktop was never closed"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    // The dead desktop's lock is gone, and the server that took its display
    // since keeps its socket. Only an X server that found the lock gone
    // could have replaced that socket, and it leaves a lock of its own.
    if let Some(other) = other_server {
        assert!(
            other.socket.remains() || other.lock.exists(),
            "removed another server's {}",
            other.socket.path.display()
        );
    }

    // The owner's next request is given a new, empty desktop of its own.
    assert_eq!(record.releases.load(Ordering::SeqCst), 1);
    let replacement = answered_private(&mut owner).await;
    assert!(replacement.driving_session.is_none());
    assert!(replacement.windows.is_empty());
    assert!(
        replacement
            .desktops
            .iter()
            .all(|desktop| desktop.id != first)
    );
    let second = replacement.desktop_id;
    assert_ne!(second, first);
    let stale = owner
        .request(&ClientMessage::Act {
            request_id: RequestId::new(7),
            request: ActRequest {
                observation_id: observation.id,
                actions: vec![],
                verification: vec![],
            },
        })
        .await
        .unwrap();
    assert!(matches!(
        stale,
        ServerMessage::Error { error, .. } if error.code == ErrorCode::StaleObservation
    ));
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
    for file in &host.started.lock().unwrap()[1].x11_files {
        assert!(!file.remains(), "left {}", file.path.display());
    }
    drop(owner);
    shutdown_tx.send(()).unwrap();
    task.await.unwrap().unwrap();
}
