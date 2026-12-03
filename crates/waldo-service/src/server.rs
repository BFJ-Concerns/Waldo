use std::{
    collections::VecDeque,
    fs,
    future::Future,
    os::unix::fs::PermissionsExt,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

use nix::{sys::socket, unistd::Uid};
use tokio::{
    net::{UnixListener, UnixStream},
    sync::{Mutex, Notify, watch},
    task::JoinSet,
};
use waldo_action::ActionExecutor;
use waldo_controller::Controller;
use waldo_niri::SessionInspector;
use waldo_protocol::{
    Capabilities, ClientMessage, ProtocolError, RequestId, SCHEMA_MAJOR_VERSION, ServerMessage,
};
use waldo_screencopy::ScreenCapturer;
use waldo_socket::{TransportError, read_frame, write_message};

use crate::{
    ServiceError,
    desktop::{
        Desktop, DesktopBackends, Desktops, NestedDesktops, NoPrivateDesktops, PrivateDesktopHost,
    },
    dispatch::dispatch,
    socket_path,
};

pub(crate) struct ServiceState {
    pub controller: Mutex<Controller>,
    pub desktops: Desktops,
    execution_quiesced: Notify,
    shutdown: watch::Sender<bool>,
    started_at: Instant,
}

impl ServiceState {
    fn new(
        idle_timeout: Duration,
        live: DesktopBackends,
        private: Arc<dyn PrivateDesktopHost>,
    ) -> Self {
        let controller = Controller::new(idle_timeout);
        let desktops = Desktops::new(controller.live_desktop(), live, private);
        let (shutdown, _) = watch::channel(false);
        Self {
            controller: Mutex::new(controller),
            desktops,
            execution_quiesced: Notify::new(),
            shutdown,
            started_at: Instant::now(),
        }
    }

    /// The capabilities a desktop's backends reported when they were
    /// connected, with the controller's own facts beside them.
    pub fn connected_capabilities(&self, desktop: &Desktop) -> Capabilities {
        let mut capabilities = desktop.capabilities.clone();
        capabilities.private_desktop = self.desktops.private_capability();
        capabilities
    }

    pub fn elapsed(&self) -> Duration {
        self.started_at.elapsed()
    }

    pub async fn finish_execution(&self, connection: waldo_protocol::ConnectionId) {
        self.controller.lock().await.finish_execution(connection);
        self.execution_quiesced.notify_waiters();
    }

    pub async fn abort_execution(
        &self,
        connection: waldo_protocol::ConnectionId,
        release_lease: bool,
    ) {
        self.controller
            .lock()
            .await
            .abort_execution(connection, release_lease);
        self.execution_quiesced.notify_waiters();
    }

    pub async fn wait_for_execution(&self, connection: waldo_protocol::ConnectionId) {
        loop {
            let notified = self.execution_quiesced.notified();
            if !self
                .controller
                .lock()
                .await
                .execution_in_progress(connection)
            {
                return;
            }
            notified.await;
        }
    }

    /// Restores backend state before each expired driving lease releases
    /// its desktop's authority.
    pub async fn cleanup_expired_lease(&self) {
        loop {
            let expired = self
                .controller
                .lock()
                .await
                .begin_idle_cleanup(self.elapsed());
            let Some(cleanup) = expired else {
                return;
            };
            if let Some(desktop) = self.desktops.get(cleanup.desktop()) {
                report_unfinished_cleanup(
                    "expired driving lease",
                    desktop.release_held_input(&cleanup),
                );
            }
            let _ = self
                .controller
                .lock()
                .await
                .stop(cleanup.desktop(), cleanup.owner());
        }
    }
}

/// A bound controller service ready to accept authenticated local clients.
pub struct ControllerService {
    listener: UnixListener,
    state: Arc<ServiceState>,
    _socket_guard: socket_path::SocketGuard,
}

impl ControllerService {
    /// Binds a private socket after rejecting symlink and ownership hazards.
    pub fn bind(
        path: impl AsRef<Path>,
        idle_timeout: Duration,
        settings: &waldo_settings::Settings,
    ) -> Result<Self, ServiceError> {
        let path = path.as_ref();
        // Private desktops live beside the controller's socket, inside the
        // same owner-only directory.
        let private: Arc<dyn PrivateDesktopHost> = match path.parent() {
            Some(directory) => Arc::new(NestedDesktops::new(
                settings.clone(),
                directory.join("desktops"),
            )),
            None => Arc::new(NoPrivateDesktops::new(
                "the controller socket has no directory to keep private desktops in",
            )),
        };
        Self::bind_with_desktops(
            path,
            idle_timeout,
            DesktopBackends::connect_live(settings)?,
            private,
        )
    }

    /// Binds with an explicit read-only inspector for tests and diagnostics.
    pub fn bind_with_inspector(
        path: impl AsRef<Path>,
        idle_timeout: Duration,
        inspector: Arc<dyn SessionInspector>,
    ) -> Result<Self, ServiceError> {
        Self::bind_with_backends(
            path,
            idle_timeout,
            inspector,
            Arc::new(waldo_screencopy::UnavailableCapturer),
        )
    }

    /// Binds with explicit read-only backends for deterministic integration tests.
    pub fn bind_with_backends(
        path: impl AsRef<Path>,
        idle_timeout: Duration,
        inspector: Arc<dyn SessionInspector>,
        capturer: Arc<dyn ScreenCapturer>,
    ) -> Result<Self, ServiceError> {
        Self::bind_with_all_backends(
            path,
            idle_timeout,
            inspector,
            capturer,
            Arc::new(waldo_action::UnavailableActionExecutor),
        )
    }

    /// Binds every controller backend explicitly for deterministic integration tests.
    pub fn bind_with_all_backends(
        path: impl AsRef<Path>,
        idle_timeout: Duration,
        inspector: Arc<dyn SessionInspector>,
        capturer: Arc<dyn ScreenCapturer>,
        executor: Arc<dyn ActionExecutor>,
    ) -> Result<Self, ServiceError> {
        Self::bind_with_desktops(
            path,
            idle_timeout,
            DesktopBackends {
                inspector,
                capturer,
                accessibility: None,
                accessibility_failure: None,
                executor,
            },
            Arc::new(NoPrivateDesktops::new(
                "this controller was bound without a private desktop host",
            )),
        )
    }

    /// Binds the live desktop's backends and the host that stands private
    /// desktops up: the seam for deterministic tests of several desktops.
    pub fn bind_with_desktops(
        path: impl AsRef<Path>,
        idle_timeout: Duration,
        live: DesktopBackends,
        private: Arc<dyn PrivateDesktopHost>,
    ) -> Result<Self, ServiceError> {
        let path = path.as_ref();
        socket_path::prepare(path)?;

        let listener = UnixListener::bind(path)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;

        Ok(Self {
            listener,
            state: Arc::new(ServiceState::new(idle_timeout, live, private)),
            _socket_guard: socket_path::SocketGuard::new(path.to_path_buf())?,
        })
    }

    /// Accepts clients until the supplied shutdown future completes.
    pub async fn run_until<F>(self, shutdown: F) -> Result<(), ServiceError>
    where
        F: Future<Output = ()>,
    {
        tokio::pin!(shutdown);
        let mut connections = JoinSet::new();
        let mut lease_reaper = tokio::time::interval(Duration::from_millis(100));
        let mut desktop_reaper = tokio::time::interval(Duration::from_secs(30));

        let result = loop {
            tokio::select! {
                _ = &mut shutdown => break Ok(()),
                accepted = self.listener.accept() => {
                    let (stream, _) = match accepted {
                        Ok(accepted) => accepted,
                        Err(error) => break Err(ServiceError::from(error)),
                    };
                    let state = Arc::clone(&self.state);
                    connections.spawn(async move {
                        if let Err(error) = handle_connection(stream, state).await {
                            eprintln!("Waldo controller connection ended: {error}");
                        }
                    });
                }
                completed = connections.join_next(), if !connections.is_empty() => {
                    if let Some(Err(error)) = completed {
                        eprintln!("Waldo controller task failed: {error}");
                    }
                }
                _ = lease_reaper.tick() => {
                    self.state.cleanup_expired_lease().await;
                }
                _ = desktop_reaper.tick() => {
                    let state = Arc::clone(&self.state);
                    connections.spawn(async move {
                        state.cleanup_idle_desktops().await;
                    });
                }
            }
        };

        // Every batch is cancelled and every lease retained before the
        // connections are told to go: each driver's connection then ends its
        // own lease as it quiesces.
        {
            let mut controller = self.state.controller.lock().await;
            for desktop in self.state.desktops.all() {
                let _ = controller.begin_lease_cleanup(desktop.id);
            }
        }
        self.state.shutdown.send_replace(true);
        while connections.join_next().await.is_some() {}
        let live = self.state.desktops.live();
        // A lease still held here belongs to a connection whose task ended
        // without quiescing; it is ended like any other.
        let unquiesced = self
            .state
            .controller
            .lock()
            .await
            .begin_lease_cleanup(live.id);
        if let Some(cleanup) = unquiesced {
            report_unfinished_cleanup("controller shutdown", live.release_held_input(&cleanup));
        }
        for desktop in self.state.desktops.all() {
            if desktop.id == live.id {
                continue;
            }
            if let Ok(unended) = self.state.end_private_desktop(desktop.id).await {
                // No private desktop outlives the controller that serves it.
                report_unfinished_cleanup("controller shutdown", unended);
            }
        }
        self.state.controller.lock().await.terminate();
        result
    }
}

/// Cleanup with no client left to answer goes to the service log, so a
/// clipboard the operator must restore by hand is never lost silently.
fn report_unfinished_cleanup(boundary: &str, limitation: Option<String>) {
    if let Some(limitation) = limitation {
        eprintln!("Waldo controller cleanup after {boundary} left state unrestored: {limitation}");
    }
}

pub(crate) fn enable_capture_capability(
    capabilities: &mut Capabilities,
    capturer: &dyn ScreenCapturer,
) {
    if capturer.available() && capabilities.screencopy.version.is_some() {
        capabilities.screencopy.available = true;
        capabilities.screencopy.limitation = None;
    }
}

pub(crate) fn enable_action_capabilities(
    capabilities: &mut Capabilities,
    executor: &dyn ActionExecutor,
) {
    if capabilities.virtual_pointer.version.is_some() {
        if let Some(limitation) = executor.limitation(waldo_protocol::ActionRoute::VirtualPointer) {
            capabilities.virtual_pointer.available = false;
            capabilities.virtual_pointer.limitation = Some(limitation);
        } else if executor.supports(waldo_protocol::ActionRoute::VirtualPointer) {
            capabilities.virtual_pointer.available = true;
            capabilities.virtual_pointer.limitation = Some(
                "cross-output drag is refused before dispatch; ordinary cross-output motion is supported"
                    .into(),
            );
        }
    }
    if capabilities.virtual_keyboard.version.is_some() {
        if let Some(limitation) = executor.limitation(waldo_protocol::ActionRoute::VirtualKeyboard)
        {
            capabilities.virtual_keyboard.available = false;
            capabilities.virtual_keyboard.limitation = Some(limitation);
        } else if executor.supports(waldo_protocol::ActionRoute::VirtualKeyboard) {
            capabilities.virtual_keyboard.available = true;
            capabilities.virtual_keyboard.limitation = None;
        }
    }
    if capabilities.clipboard.version.is_some() {
        if let Some(limitation) = executor.limitation(waldo_protocol::ActionRoute::Clipboard) {
            capabilities.clipboard.available = false;
            capabilities.clipboard.limitation = Some(limitation);
        } else if executor.supports(waldo_protocol::ActionRoute::Clipboard) {
            capabilities.clipboard.available = true;
            capabilities.clipboard.limitation =
                executor.caveat(waldo_protocol::ActionRoute::Clipboard);
        }
    }
}

async fn handle_connection(
    mut stream: UnixStream,
    state: Arc<ServiceState>,
) -> Result<(), ServiceError> {
    let peer_process = authenticate_peer(&stream)?;

    let mut shutdown = state.shutdown.subscribe();
    if *shutdown.borrow() {
        return Ok(());
    }
    // The handshake's client identity is validated on decoding; the
    // controller tracks connections, not their logical names.
    let request_id = loop {
        let first = tokio::select! {
            _ = shutdown.changed() => return Ok(()),
            message = read_client_message(&mut stream) => message?,
        };
        match first {
            IncomingMessage::Valid(ClientMessage::Hello {
                request_id,
                schema_major,
                ..
            }) if schema_major == SCHEMA_MAJOR_VERSION => break request_id,
            IncomingMessage::Valid(ClientMessage::Hello {
                request_id,
                schema_major,
                ..
            }) => {
                write_message(
                    &mut stream,
                    &ServerMessage::Error {
                        request_id: Some(request_id),
                        error: ProtocolError::incompatible_schema(
                            SCHEMA_MAJOR_VERSION,
                            schema_major,
                        ),
                    },
                )
                .await?;
                return Ok(());
            }
            IncomingMessage::Valid(other) => {
                write_message(
                    &mut stream,
                    &invalid_request_response(
                        Some(other.request_id()),
                        "the first message must be hello",
                    ),
                )
                .await?;
            }
            IncomingMessage::Invalid(response) => {
                write_message(&mut stream, &response).await?;
            }
        }
    };

    let connection_id = state.controller.lock().await.connect();
    write_message(
        &mut stream,
        &ServerMessage::Connected {
            request_id,
            connection_id,
            capabilities: state.connected_capabilities(&state.desktops.live()),
        },
    )
    .await?;

    let result = connection_loop(stream, Arc::clone(&state), connection_id, peer_process).await;
    let _ = state.controller.lock().await.disconnect(connection_id);
    result
}

async fn connection_loop(
    stream: UnixStream,
    state: Arc<ServiceState>,
    connection_id: waldo_protocol::ConnectionId,
    peer_process: u32,
) -> Result<(), ServiceError> {
    let (reader, writer) = stream.into_split();
    let writer = Arc::new(Mutex::new(writer));
    // Reading a frame is not cancel-safe: a frame half read when another
    // `select!` branch wins would be lost and the stream desynchronised.
    // The reader task owns the read half and hands over whole messages; the
    // channel's `recv` is cancel-safe.
    let (mut incoming, reader_task) = spawn_message_reader(reader);
    let _reader_task = AbortOnDrop(reader_task);
    let mut shutdown = state.shutdown.subscribe();
    let mut queued = VecDeque::new();
    let mut active_act: Option<tokio::task::JoinHandle<Result<(), TransportError>>> = None;

    loop {
        if *shutdown.borrow() {
            quiesce_connection(&state, connection_id, &mut active_act).await;
            return Ok(());
        }
        if active_act.is_none() {
            let message = if let Some(message) = queued.pop_front() {
                message
            } else {
                tokio::select! {
                    _ = shutdown.changed() => {
                        quiesce_connection(&state, connection_id, &mut active_act).await;
                        return Ok(());
                    }
                    message = next_message(&mut incoming) => match message {
                        Ok(IncomingMessage::Valid(message)) => message,
                        Ok(IncomingMessage::Invalid(response)) => {
                            if let Err(error) = write_message(&mut *writer.lock().await, &response).await {
                                quiesce_connection(&state, connection_id, &mut active_act).await;
                                return Err(error.into());
                            }
                            continue;
                        }
                        Err(TransportError::ConnectionClosed) => {
                            quiesce_connection(&state, connection_id, &mut active_act).await;
                            return Ok(());
                        }
                        Err(error) => {
                            quiesce_connection(&state, connection_id, &mut active_act).await;
                            return Err(error.into());
                        }
                    }
                }
            };

            if matches!(&message, ClientMessage::Act { .. }) {
                let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
                let request_state = Arc::clone(&state);
                let request_writer = Arc::clone(&writer);
                active_act = Some(tokio::spawn(async move {
                    let response = dispatch(
                        message,
                        &request_state,
                        connection_id,
                        peer_process,
                        Some(ready_tx),
                    )
                    .await;
                    write_message(&mut *request_writer.lock().await, &response).await
                }));
                // Do not accept a later Stop until the earlier Act has either
                // established its cancellation boundary or failed preflight.
                let _ = ready_rx.await;
            } else {
                let response = dispatch(message, &state, connection_id, peer_process, None).await;
                if let Err(error) = write_message(&mut *writer.lock().await, &response).await {
                    quiesce_connection(&state, connection_id, &mut active_act).await;
                    return Err(error.into());
                }
            }
            continue;
        }

        let active = active_act.as_mut().expect("active Act was checked above");
        tokio::select! {
            _ = shutdown.changed() => {
                quiesce_connection(&state, connection_id, &mut active_act).await;
                return Ok(());
            }
            completed = active => {
                active_act = None;
                match completed {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        quiesce_connection(&state, connection_id, &mut active_act).await;
                        return Err(error.into());
                    }
                    Err(error) => {
                        quiesce_connection(&state, connection_id, &mut active_act).await;
                        return Err(ServiceError::ConnectionTask(error.to_string()));
                    }
                }
            }
            message = next_message(&mut incoming) => {
                match message {
                    Ok(IncomingMessage::Valid(message @ (ClientMessage::Stop { .. } | ClientMessage::Handover { .. }))) => {
                        // Authority-ending operations may overtake an Act to
                        // cancel it, but cannot respond until it has quiesced.
                        let response =
                            dispatch(message, &state, connection_id, peer_process, None).await;
                        if let Err(error) = write_message(&mut *writer.lock().await, &response).await {
                            quiesce_connection(&state, connection_id, &mut active_act).await;
                            return Err(error.into());
                        }
                    }
                    Ok(IncomingMessage::Valid(message)) => queued.push_back(message),
                    Ok(IncomingMessage::Invalid(response)) => {
                        if let Err(error) = write_message(&mut *writer.lock().await, &response).await {
                            quiesce_connection(&state, connection_id, &mut active_act).await;
                            return Err(error.into());
                        }
                    }
                    Err(TransportError::ConnectionClosed) => {
                        quiesce_connection(&state, connection_id, &mut active_act).await;
                        return Ok(());
                    }
                    Err(error) => {
                        quiesce_connection(&state, connection_id, &mut active_act).await;
                        return Err(error.into());
                    }
                }
            }
        }
    }
}

/// Reads client messages until the stream fails or closes, ending with the
/// error that stopped it, or when the connection loop drops the receiver.
fn spawn_message_reader(
    mut reader: tokio::net::unix::OwnedReadHalf,
) -> (
    tokio::sync::mpsc::Receiver<Result<IncomingMessage, TransportError>>,
    tokio::task::JoinHandle<()>,
) {
    let (sender, receiver) = tokio::sync::mpsc::channel(1);
    let task = tokio::spawn(async move {
        loop {
            let message = read_client_message(&mut reader).await;
            let stopped = message.is_err();
            if sender.send(message).await.is_err() || stopped {
                return;
            }
        }
    });
    (receiver, task)
}

async fn next_message(
    incoming: &mut tokio::sync::mpsc::Receiver<Result<IncomingMessage, TransportError>>,
) -> Result<IncomingMessage, TransportError> {
    incoming
        .recv()
        .await
        .unwrap_or(Err(TransportError::ConnectionClosed))
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

enum IncomingMessage {
    Valid(ClientMessage),
    Invalid(Box<ServerMessage>),
}

async fn read_client_message<R>(reader: &mut R) -> Result<IncomingMessage, TransportError>
where
    R: tokio::io::AsyncRead + Unpin,
{
    let payload = read_frame(reader).await?;
    let value: serde_json::Value = match serde_json::from_slice(&payload) {
        Ok(value) => value,
        Err(_) => {
            return Ok(IncomingMessage::Invalid(Box::new(
                invalid_request_response(None, "request frame is not valid JSON"),
            )));
        }
    };
    let request_id = value
        .get("request_id")
        .and_then(serde_json::Value::as_u64)
        .map(RequestId::new);
    match serde_json::from_value(value) {
        Ok(message) => Ok(IncomingMessage::Valid(message)),
        Err(_) => Ok(IncomingMessage::Invalid(Box::new(
            invalid_request_response(request_id, "request does not match the protocol schema"),
        ))),
    }
}

fn invalid_request_response(request_id: Option<RequestId>, message: &str) -> ServerMessage {
    ServerMessage::Error {
        request_id,
        error: ProtocolError::invalid_request(message),
    }
}

async fn quiesce_connection(
    state: &ServiceState,
    connection_id: waldo_protocol::ConnectionId,
    active_act: &mut Option<tokio::task::JoinHandle<Result<(), TransportError>>>,
) {
    let cleanups = {
        let mut controller = state.controller.lock().await;
        let cleanups = controller.begin_stop(connection_id).unwrap_or_default();
        if cleanups.is_empty() {
            let _ = controller.disconnect(connection_id);
        }
        cleanups
    };
    if let Some(active) = active_act.take() {
        let _ = active.await;
    }
    // An unexpected request-task panic must not leave the exclusion marker set.
    state.finish_execution(connection_id).await;
    if !cleanups.is_empty() {
        for cleanup in &cleanups {
            if let Some(desktop) = state.desktops.get(cleanup.desktop()) {
                report_unfinished_cleanup(
                    "disconnected driver",
                    desktop.release_held_input(cleanup),
                );
            }
        }
        let _ = state.controller.lock().await.disconnect(connection_id);
    }
}

/// Admits a peer running as the controller's own user and returns its
/// process identifier.
fn authenticate_peer(stream: &UnixStream) -> Result<u32, ServiceError> {
    let credentials = socket::getsockopt(stream, socket::sockopt::PeerCredentials)
        .map_err(|error| ServiceError::PeerCredential(error.to_string()))?;
    let expected = Uid::effective().as_raw();
    if credentials.uid() != expected {
        return Err(ServiceError::PeerCredential(format!(
            "peer uid {} does not match controller uid {expected}",
            credentials.uid()
        )));
    }
    u32::try_from(credentials.pid())
        .map_err(|_| ServiceError::PeerCredential("the peer has no process identifier".into()))
}

#[cfg(test)]
mod tests {
    use waldo_action::{ActionExecution, ActionExecutionFailure, ActionExecutor};
    use waldo_controller::ExecutionToken;
    use waldo_protocol::{Action, ActionRoute, Capabilities};

    use super::enable_action_capabilities;

    struct BlockedClipboard;

    impl ActionExecutor for BlockedClipboard {
        fn execute(
            &self,
            _action: &Action,
            _cancellation: &ExecutionToken,
        ) -> Result<ActionExecution, ActionExecutionFailure> {
            unreachable!("capability test does not execute actions")
        }

        fn supports(&self, route: ActionRoute) -> bool {
            route == ActionRoute::Clipboard
        }

        fn limitation(&self, route: ActionRoute) -> Option<String> {
            (route == ActionRoute::Clipboard)
                .then(|| "clipboard mutation blocked by unresolved restoration".into())
        }
    }

    #[test]
    fn query_clipboard_capability_surfaces_payload_free_restoration_failure() {
        let mut capabilities = Capabilities::unavailable();
        capabilities.clipboard.version = Some("runtime-discovered".into());

        enable_action_capabilities(&mut capabilities, &BlockedClipboard);

        assert!(!capabilities.clipboard.available);
        assert_eq!(
            capabilities.clipboard.limitation.as_deref(),
            Some("clipboard mutation blocked by unresolved restoration")
        );
    }

    struct FailedBackends;

    impl ActionExecutor for FailedBackends {
        fn execute(
            &self,
            _action: &Action,
            _cancellation: &ExecutionToken,
        ) -> Result<ActionExecution, ActionExecutionFailure> {
            unreachable!("capability test does not execute actions")
        }

        fn supports(&self, _route: ActionRoute) -> bool {
            false
        }

        fn limitation(&self, route: ActionRoute) -> Option<String> {
            matches!(route, ActionRoute::VirtualPointer | ActionRoute::Clipboard)
                .then(|| format!("{route:?} initialisation failed: compositor went away"))
        }
    }

    #[test]
    fn query_names_why_an_advertised_backend_failed_to_initialise() {
        let mut capabilities = Capabilities::unavailable();
        capabilities.virtual_pointer.version = Some("runtime-discovered".into());
        capabilities.clipboard.version = Some("runtime-discovered".into());

        enable_action_capabilities(&mut capabilities, &FailedBackends);

        assert!(!capabilities.virtual_pointer.available);
        assert_eq!(
            capabilities.virtual_pointer.limitation.as_deref(),
            Some("VirtualPointer initialisation failed: compositor went away")
        );
        assert!(!capabilities.clipboard.available);
        assert_eq!(
            capabilities.clipboard.limitation.as_deref(),
            Some("Clipboard initialisation failed: compositor went away")
        );
    }

    #[tokio::test]
    #[ignore = "requires Niri, Xvfb, AT-SPI and a systemd user manager"]
    async fn idle_reaper_ends_the_desktop_and_its_application() {
        use std::{
            fs,
            io::Write,
            os::unix::fs::DirBuilderExt,
            path::PathBuf,
            process::{Command, Stdio},
            sync::Arc,
            time::{Duration, Instant},
        };

        use waldo_niri::UnavailableInspector;
        use waldo_protocol::DesktopSelector;

        use super::{ControllerService, DesktopBackends, NestedDesktops};

        struct TestDirectory(PathBuf);
        impl Drop for TestDirectory {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        let root = std::env::temp_dir().join(format!("wdi-{}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        let root = TestDirectory(root);
        let settings = waldo_settings::Settings::from_sources(None, [], None).unwrap();
        let service = ControllerService::bind_with_desktops(
            root.0.join("controller.sock"),
            Duration::from_secs(30),
            DesktopBackends::inspection_only(Arc::new(UnavailableInspector::new(
                "test live desktop",
            ))),
            Arc::new(NestedDesktops::new(settings, root.0.join("desktops"))),
        )
        .unwrap();
        let state = Arc::clone(&service.state);
        let owner = state.controller.lock().await.connect();
        let id = state
            .select_desktop(Some(DesktopSelector::Private), owner)
            .await
            .unwrap()
            .id;

        // Block the application until PrepareLaunch has adopted it, as the
        // launcher does before exec. Observe it alive before expiring it.
        let mut app = Command::new("sh")
            .args(["-c", "read -r start && exec sleep 60"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let environment = state.prepare_launch(id, app.id()).await.unwrap();
        app.stdin.take().unwrap().write_all(b"start\n").unwrap();
        let wayland = PathBuf::from(&environment.set["WAYLAND_DISPLAY"]);
        let executable = format!("/proc/{}/comm", app.id());
        let start_deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if fs::read_to_string(&executable).is_ok_and(|name| name.trim() == "sleep") {
                break;
            }
            assert!(app.try_wait().unwrap().is_none(), "test application exited");
            assert!(
                Instant::now() < start_deadline,
                "test application did not exec"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(std::os::unix::net::UnixStream::connect(&wayland).is_ok());

        // The reaper ticks when the service starts. Advance the last-use
        // timestamp to its deadline before the tick, without waiting hours.
        state.desktops.get(id).unwrap().age_to_idle_deadline();
        let (shutdown, stopped) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(service.run_until(async {
            let _ = stopped.await;
        }));
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = app.try_wait().unwrap() {
                assert!(!status.success(), "the test application exited on its own");
                break;
            }
            assert!(
                Instant::now() < deadline,
                "idle cleanup left the application running"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // Check before shutting down the controller, which would itself
        // close every desktop regardless of how recently it was used.
        assert!(state.desktops.get(id).is_none());
        while wayland.parent().unwrap().exists() {
            assert!(
                Instant::now() < deadline,
                "idle cleanup left its runtime directory"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(std::os::unix::net::UnixStream::connect(&wayland).is_err());
        shutdown.send(()).unwrap();
        server.await.unwrap().unwrap();
    }
}
