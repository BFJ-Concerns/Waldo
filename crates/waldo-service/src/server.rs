use std::{
    collections::VecDeque,
    fs,
    future::Future,
    num::NonZeroU64,
    os::unix::fs::PermissionsExt,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

use nix::{sys::socket, unistd::Uid};
use tokio::{
    io::{AsyncWrite, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    sync::{Mutex, Notify, watch},
    task::JoinSet,
};
use waldo_action::ActionExecutor;
use waldo_controller::{
    BackendCleanup, Controller, DrivingSession, LeaseEnding, LeaseError, SessionCleanup,
};
use waldo_niri::SessionInspector;
use waldo_protocol::{
    Capabilities, ClientMessage, DesktopId, ProtocolError, RequestId, SCHEMA_MAJOR_VERSION,
    ServerMessage,
};
use waldo_screencopy::ScreenCapturer;
use waldo_socket::{TransportError, read_frame, write_message};

use crate::{
    ServiceError,
    desktop::{
        Desktop, DesktopBackends, DesktopEnd, Desktops, NestedDesktops, NoPrivateDesktops,
        PRIVATE_DESKTOP_IDLE_TIMEOUT, PrivateDesktopHost,
    },
    dispatch::{Reply, answer},
    socket_path,
};

pub(crate) struct ServiceState {
    pub controller: Mutex<Controller>,
    pub desktops: Desktops,
    execution_quiesced: Notify,
    /// Woken whenever a lease ending is consumed, for callers waiting on an
    /// ending another caller holds.
    lease_ending_finished: Notify,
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
            lease_ending_finished: Notify::new(),
            shutdown,
            started_at: Instant::now(),
        }
    }

    /// The capabilities a desktop's backends reported when they were
    /// connected, with the controller's own facts beside them.
    pub async fn connected_capabilities(&self, desktop: &Desktop) -> Capabilities {
        let mut capabilities = desktop.capabilities.clone();
        capabilities.private_desktop = self.desktops.private_capability().await;
        capabilities
    }

    pub fn elapsed(&self) -> Duration {
        self.started_at.elapsed()
    }

    pub async fn finish_execution(&self, connection: waldo_protocol::ConnectionId) {
        self.controller
            .lock()
            .await
            .finish_execution(connection, self.elapsed());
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
            .abort_execution(connection, release_lease, self.elapsed());
        self.execution_quiesced.notify_waiters();
    }

    /// Waits until no batch runs on the desktop.
    pub async fn wait_for_execution(&self, desktop: waldo_protocol::DesktopId) {
        loop {
            let notified = self.execution_quiesced.notified();
            if !self.controller.lock().await.execution_on(desktop) {
                return;
            }
            notified.await;
        }
    }

    /// Carries a lease's ending to its end, and returns a payload-free
    /// reason when the desktop's state was left unrestored.
    ///
    /// Every end of a lease — Stop, a disconnect, idle expiry, the end of
    /// its desktop, the controller's shutdown — comes here, in one order:
    /// the controller grants the ending, the lease's batch stops touching
    /// the backends, the backends are restored under the grant (see
    /// [`crate::desktop::Desktop::release_held_input`]), and the grant is
    /// consumed to end the lease, which leaves nothing of it for the next
    /// one to meet. A caller that finds the ending already
    /// under way waits for it instead, and takes it over if it is abandoned
    /// with the lease kept.
    pub async fn end_lease(&self, ending: LeaseEnding) -> Option<String> {
        self.carry_ending(ending, Controller::end_lease).await
    }

    /// Ends a lease that lapsed, as [`Self::end_lease`] does. Nobody waits
    /// for a reply, so what the cleanup left undone goes to the service log
    /// and to the desktop's next driver.
    async fn end_lapsed_lease(&self, boundary: &str, ending: LeaseEnding) {
        report_unfinished_cleanup(
            boundary,
            self.carry_ending(ending, Controller::end_lapsed_lease)
                .await,
        );
    }

    /// Carries `ending` to its end, consuming its grant with `end`.
    async fn carry_ending(
        &self,
        mut ending: LeaseEnding,
        end: fn(&mut Controller, SessionCleanup),
    ) -> Option<String> {
        loop {
            let (desktop, session, outcome) = match ending {
                LeaseEnding::Granted(mut cleanup) => {
                    self.wait_for_execution(cleanup.desktop()).await;
                    let desktop = self.desktops.get(cleanup.desktop());
                    let attempt = match &desktop {
                        Some(desktop) => desktop.release_held_input(&cleanup),
                        // A lease's desktop is kept until the lease has
                        // ended. Were it gone all the same, nothing here
                        // would have been released, and the report says so.
                        None => BackendCleanup {
                            other: Some(format!(
                                "desktop {} was gone before its lease ended, so its held input was not released and its clipboard was not put back",
                                cleanup.desktop()
                            )),
                            ..BackendCleanup::default()
                        },
                    };
                    let limitation = cleanup.record_attempt(attempt);
                    {
                        let mut controller = self.controller.lock().await;
                        end(&mut controller, cleanup);
                        if let Some(desktop) = &desktop {
                            desktop.forget_ended_lease();
                        }
                    }
                    self.lease_ending_finished.notify_waiters();
                    return limitation;
                }
                LeaseEnding::Underway {
                    desktop,
                    session,
                    outcome,
                } => (desktop, session, outcome),
            };
            let finished = self.lease_ending_finished.notified();
            let next = self
                .controller
                .lock()
                .await
                .continue_lease_ending(desktop, session);
            ending = match next {
                None => return outcome.limitation().map(str::to_owned),
                Some(LeaseEnding::Underway { .. }) => {
                    finished.await;
                    LeaseEnding::Underway {
                        desktop,
                        session,
                        outcome,
                    }
                }
                Some(granted) => granted,
            };
        }
    }

    /// Reports what a clean-up left undone where the reply that said so could
    /// not be written: to the service log, and to the next driver of each
    /// desktop still served.
    async fn report_undelivered(&self, unrestored: Vec<(DesktopId, String)>) {
        for (desktop, limitation) in unrestored {
            self.controller
                .lock()
                .await
                .leave_lapse_report(desktop, limitation.clone());
            report_unfinished_cleanup("a request whose client had gone", Some(limitation));
        }
    }

    /// Transfers a lease whose old session's cleanup ran under `cleanup`.
    pub async fn hand_over(
        &self,
        mut cleanup: SessionCleanup,
        target: waldo_protocol::ConnectionId,
        attempt: BackendCleanup,
    ) -> (Result<DrivingSession, LeaseError>, Option<String>) {
        let limitation = cleanup.record_attempt(attempt);
        let desktop = self.desktops.get(cleanup.desktop());
        let handed = {
            let mut controller = self.controller.lock().await;
            let handed = controller.handover(cleanup, target, self.elapsed());
            // A refused handover keeps the lease, and with it the clipboard
            // its next ending tries to restore again.
            if handed.is_ok()
                && let Some(desktop) = &desktop
            {
                desktop.forget_ended_lease();
            }
            handed
        };
        self.lease_ending_finished.notify_waiters();
        (handed, limitation)
    }

    /// Ends each expired driving lease, restoring its desktop's backends
    /// before the lease releases the desktop's authority.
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
            self.end_lapsed_lease("expired driving lease", LeaseEnding::Granted(cleanup))
                .await;
        }
    }
}

/// A bound controller service ready to accept authenticated local clients.
pub struct ControllerService {
    listener: UnixListener,
    state: Arc<ServiceState>,
    _socket_guard: socket_path::SocketGuard,
    private_desktop_idle_timeout: Duration,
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
            private_desktop_idle_timeout: PRIVATE_DESKTOP_IDLE_TIMEOUT,
        })
    }

    /// Overrides private desktop expiry for a product proof.
    pub fn with_private_desktop_idle_timeout(mut self, seconds: NonZeroU64) -> Self {
        self.private_desktop_idle_timeout = Duration::from_secs(seconds.get());
        self
    }

    /// Accepts clients until the supplied shutdown future completes.
    pub async fn run_until<F>(self, shutdown: F) -> Result<(), ServiceError>
    where
        F: Future<Output = ()>,
    {
        tokio::pin!(shutdown);
        let mut connections = JoinSet::new();
        let mut lease_reaper = tokio::time::interval(Duration::from_millis(100));
        let desktop_timeout = self.private_desktop_idle_timeout;
        // The first sweep waits its turn too: there is no private desktop yet
        // for one to find, and one due at once would run at no certain moment
        // among the first requests.
        let sweep_every = Duration::from_secs(30).min(desktop_timeout / 4);
        let mut desktop_reaper =
            tokio::time::interval_at(tokio::time::Instant::now() + sweep_every, sweep_every);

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
                        state.reap_unused_desktops(desktop_timeout).await;
                    });
                }
            }
        };

        // Every batch is cancelled and no new driving starts before the
        // connections are told to go: each driver's connection then ends its
        // own leases as it quiesces.
        self.state.controller.lock().await.begin_shutdown();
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
        if let Some(ending) = unquiesced {
            report_unfinished_cleanup("controller shutdown", self.state.end_lease(ending).await);
        }
        for desktop in self.state.desktops.all() {
            if desktop.id == live.id {
                continue;
            }
            if let Ok(unended) = self
                .state
                .end_private_desktop(desktop.id, DesktopEnd::Shutdown)
                .await
            {
                // No private desktop outlives the controller that serves it.
                report_unfinished_cleanup("controller shutdown", unended);
            }
        }
        self.state.controller.lock().await.terminate();
        result
    }
}

/// Cleanup with no client left to answer goes to the service log, so the
/// operator can learn of a clipboard that was lost even where no later
/// driver comes to be told.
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
                write_unless_shutdown(
                    &mut stream,
                    &ServerMessage::Error {
                        request_id: Some(request_id),
                        error: ProtocolError::incompatible_schema(
                            SCHEMA_MAJOR_VERSION,
                            schema_major,
                        ),
                    },
                    &mut shutdown,
                )
                .await?;
                return Ok(());
            }
            IncomingMessage::Valid(other) => {
                let response = invalid_request_response(
                    Some(other.request_id()),
                    "the first message must be hello",
                );
                if !write_unless_shutdown(&mut stream, &response, &mut shutdown).await? {
                    return Ok(());
                }
            }
            IncomingMessage::Invalid(response) => {
                if !write_unless_shutdown(&mut stream, &response, &mut shutdown).await? {
                    return Ok(());
                }
            }
        }
    };

    let capabilities = state.connected_capabilities(&state.desktops.live()).await;
    let connection_id = state.controller.lock().await.connect();
    let connected = write_unless_shutdown(
        &mut stream,
        &ServerMessage::Connected {
            request_id,
            connection_id,
            capabilities,
            live_desktop: Some(state.desktops.live().id),
        },
        &mut shutdown,
    )
    .await;

    let result = match connected {
        Ok(true) => connection_loop(stream, Arc::clone(&state), connection_id, peer_process).await,
        Ok(false) => Ok(()),
        Err(error) => Err(error.into()),
    };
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
    // The write half outlives serving: dropping it closes the client's
    // side, and the client must not see that before the controller has
    // forgotten the connection.
    let writer = Arc::new(Mutex::new(writer));
    let mut active_act = None;
    let result = serve_connection(
        reader,
        &writer,
        &state,
        connection_id,
        peer_process,
        &mut active_act,
    )
    .await;
    quiesce_connection(&state, connection_id, &mut active_act).await;
    drop(writer);
    result
}

/// Serves one connection's requests until it closes, fails or the
/// controller shuts down, leaving any Act still running in `active_act`
/// for the caller to quiesce.
async fn serve_connection(
    reader: tokio::net::unix::OwnedReadHalf,
    writer: &Arc<Mutex<tokio::net::unix::OwnedWriteHalf>>,
    state: &Arc<ServiceState>,
    connection_id: waldo_protocol::ConnectionId,
    peer_process: u32,
    active_act: &mut Option<tokio::task::JoinHandle<Result<(), TransportError>>>,
) -> Result<(), ServiceError> {
    // Reading a frame is not cancel-safe: a frame half read when another
    // `select!` branch wins would be lost and the stream desynchronised.
    // The reader task owns the read half and hands over whole messages; the
    // channel's `recv` is cancel-safe.
    let (mut incoming, reader_task) = spawn_message_reader(reader);
    let _reader_task = AbortOnDrop(reader_task);
    let mut shutdown = state.shutdown.subscribe();
    let mut queued = VecDeque::new();

    loop {
        if *shutdown.borrow() {
            return Ok(());
        }
        let Some(active) = active_act.as_mut() else {
            let message = if let Some(message) = queued.pop_front() {
                message
            } else {
                tokio::select! {
                    _ = shutdown.changed() => return Ok(()),
                    message = next_message(&mut incoming) => match message {
                        Ok(IncomingMessage::Valid(message)) => message,
                        Ok(IncomingMessage::Invalid(response)) => {
                            if !write_unless_shutdown(&mut *writer.lock().await, &response, &mut shutdown).await? {
                                return Ok(());
                            }
                            continue;
                        }
                        Err(TransportError::ConnectionClosed) => return Ok(()),
                        Err(error) => return Err(error.into()),
                    }
                }
            };

            if matches!(&message, ClientMessage::Act { .. }) {
                let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
                let request_state = Arc::clone(state);
                let request_writer = Arc::clone(writer);
                let mut request_shutdown = state.shutdown.subscribe();
                *active_act = Some(tokio::spawn(async move {
                    let reply = answer(
                        message,
                        &request_state,
                        connection_id,
                        peer_process,
                        Some(ready_tx),
                    )
                    .await;
                    write_reply(
                        &request_writer,
                        Vec::new(),
                        reply,
                        &request_state,
                        &mut request_shutdown,
                    )
                    .await
                    .map(drop)
                }));
                // Do not accept a later Stop until the earlier Act has either
                // established its cancellation boundary or failed preflight.
                let _ = ready_rx.await;
            } else {
                let reply = answer(message, state, connection_id, peer_process, None).await;
                if !write_reply(writer, Vec::new(), reply, state, &mut shutdown).await? {
                    return Ok(());
                }
            }
            continue;
        };

        tokio::select! {
            _ = shutdown.changed() => return Ok(()),
            completed = active => {
                *active_act = None;
                match completed {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => return Err(error.into()),
                    Err(error) => return Err(ServiceError::ConnectionTask(error.to_string())),
                }
            }
            message = next_message(&mut incoming) => {
                match message {
                    Ok(IncomingMessage::Valid(message @ (ClientMessage::Stop { .. } | ClientMessage::Handover { .. }))) => {
                        // A Stop withdraws every Act queued behind the one
                        // it overtakes, which would otherwise run after the
                        // Stop had returned. Their answers are written only
                        // once the Stop has been served, so a client slow to
                        // read cannot hold the Stop back.
                        let withdrawn = if matches!(message, ClientMessage::Stop { .. }) {
                            withdraw_queued_acts(&mut queued)
                        } else {
                            Vec::new()
                        };
                        // Authority-ending operations may overtake an Act to
                        // cancel it, but cannot respond until it has quiesced.
                        let reply =
                            answer(message, state, connection_id, peer_process, None).await;
                        if !write_reply(writer, withdrawn, reply, state, &mut shutdown).await? {
                            return Ok(());
                        }
                    }
                    Ok(IncomingMessage::Valid(message)) => queued.push_back(message),
                    Ok(IncomingMessage::Invalid(response)) => {
                        if !write_unless_shutdown(&mut *writer.lock().await, &response, &mut shutdown).await? {
                            return Ok(());
                        }
                    }
                    Err(TransportError::ConnectionClosed) => return Ok(()),
                    Err(error) => return Err(error.into()),
                }
            }
        }
    }
}

/// Writes one message to a client unless the controller shuts down first,
/// and says whether it was written.
///
/// A client that has stopped reading would otherwise hold its connection,
/// and with it the controller's shutdown, for as long as it chose. A write
/// it blocks is abandoned once shutdown begins, and the stream's write side
/// is shut so that no later frame follows the unfinished one. The write is
/// polled before shutdown, so one the socket can take at once still goes
/// out; a reply that needs the client to drain its buffer first is not
/// waited for, and requests still queued are not served.
async fn write_unless_shutdown<W>(
    writer: &mut W,
    message: &ServerMessage,
    shutdown: &mut watch::Receiver<bool>,
) -> Result<bool, TransportError>
where
    W: AsyncWrite + Unpin,
{
    let written = tokio::select! {
        biased;
        written = write_message(&mut *writer, message) => Some(written),
        _ = shutdown.wait_for(|shutdown| *shutdown) => None,
    };
    match written {
        Some(written) => written.map(|()| true),
        None => {
            let _ = writer.shutdown().await;
            Ok(false)
        }
    }
}

/// Writes a request's reply after the messages `before` it, each as
/// [`write_unless_shutdown`] does.
/// Where it could not be written, what it was to say of an unfinished
/// clean-up is reported elsewhere.
async fn write_reply(
    writer: &Mutex<tokio::net::unix::OwnedWriteHalf>,
    before: Vec<ServerMessage>,
    reply: Reply,
    state: &ServiceState,
    shutdown: &mut watch::Receiver<bool>,
) -> Result<bool, TransportError> {
    let Reply {
        message,
        unrestored,
    } = reply;
    let mut written = Ok(true);
    for message in before.iter().chain(std::iter::once(&message)) {
        written = write_unless_shutdown(&mut *writer.lock().await, message, shutdown).await;
        if !matches!(written, Ok(true)) {
            state.report_undelivered(unrestored).await;
            break;
        }
    }
    written
}

/// Takes every Act out of a connection's queue, leaving its other requests
/// in order, and returns the answer to each: cancelled, with none of its
/// actions run.
fn withdraw_queued_acts(queued: &mut VecDeque<ClientMessage>) -> Vec<ServerMessage> {
    let mut withdrawn = Vec::new();
    queued.retain(|message| match message {
        ClientMessage::Act { request_id, .. } => {
            withdrawn.push(ServerMessage::Error {
                request_id: Some(*request_id),
                error: ProtocolError::cancelled(
                    "a stop sent after this act withdrew it before it ran; none of its actions ran",
                ),
            });
            false
        }
        _ => true,
    });
    withdrawn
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
    // The connection's leases begin ending and it is forgotten in one step,
    // so a batch still in preflight cannot take a lease that nothing ends.
    let endings = {
        let mut controller = state.controller.lock().await;
        let endings = controller.begin_stop(connection_id).unwrap_or_default();
        let _ = controller.disconnect(connection_id);
        endings
    };
    if let Some(active) = active_act.take() {
        let _ = active.await;
    }
    // An unexpected request-task panic must not leave the exclusion marker set.
    state.finish_execution(connection_id).await;
    for ending in endings {
        state.end_lapsed_lease("disconnected driver", ending).await;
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

/// The message a request is answered with, for tests that serve one without a
/// connection.
#[cfg(test)]
async fn dispatch(
    message: ClientMessage,
    state: &ServiceState,
    connection_id: waldo_protocol::ConnectionId,
    peer_process: u32,
    act_ready: Option<tokio::sync::oneshot::Sender<()>>,
) -> ServerMessage {
    answer(message, state, connection_id, peer_process, act_ready)
        .await
        .message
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
    async fn an_unread_connected_reply_leaves_no_connection_registered() {
        use std::{sync::Arc, time::Duration};

        use tokio::net::UnixStream;
        use waldo_niri::UnavailableInspector;
        use waldo_protocol::{
            ClientId, ClientMessage, ConnectionId, RequestId, SCHEMA_MAJOR_VERSION,
        };

        let state = Arc::new(super::ServiceState::new(
            Duration::from_secs(30),
            super::DesktopBackends::inspection_only(Arc::new(UnavailableInspector::new(
                "test only",
            ))),
            Arc::new(super::NoPrivateDesktops::new("test only")),
        ));
        let (mut client, server) = UnixStream::pair().unwrap();
        super::write_message(
            &mut client,
            &ClientMessage::Hello {
                request_id: RequestId::new(1),
                client_id: ClientId::new("disconnected-client").unwrap(),
                schema_major: SCHEMA_MAJOR_VERSION,
            },
        )
        .await
        .unwrap();
        drop(client);

        let error = super::handle_connection(server, Arc::clone(&state))
            .await
            .unwrap_err();
        assert!(
            matches!(
                &error,
                super::ServiceError::Transport(waldo_socket::TransportError::Io(error))
                    if error.kind() == std::io::ErrorKind::BrokenPipe
            ),
            "{error:?}"
        );
        let mut controller = state.controller.lock().await;
        assert!(!controller.is_connected(ConnectionId::new(1)));
        assert_eq!(controller.connect(), ConnectionId::new(2));
    }

    #[tokio::test]
    async fn shutdown_abandons_a_blocked_handshake_refusal() {
        use std::{io::ErrorKind, sync::Arc, time::Duration};

        use tokio::net::UnixStream;
        use waldo_niri::UnavailableInspector;
        use waldo_protocol::{ClientId, ClientMessage, RequestId, SCHEMA_MAJOR_VERSION};

        let state = Arc::new(super::ServiceState::new(
            Duration::from_secs(30),
            super::DesktopBackends::inspection_only(Arc::new(UnavailableInspector::new(
                "test only",
            ))),
            Arc::new(super::NoPrivateDesktops::new("test only")),
        ));
        let (mut client, server) = UnixStream::pair().unwrap();
        server.writable().await.unwrap();
        // Prime the outbound buffer without reading from the client. The
        // inbound half stays free to deliver the incompatible Hello.
        let filler = [0; 4096];
        let mut filled = 0;
        loop {
            match server.try_write(&filler) {
                Ok(0) => panic!("socket closed while filling the send buffer"),
                Ok(count) => filled += count,
                Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                Err(error) => panic!("could not fill send buffer: {error}"),
            }
        }
        assert!(filled > 0);
        super::write_message(
            &mut client,
            &ClientMessage::Hello {
                request_id: RequestId::new(1),
                client_id: ClientId::new("refused-non-reader").unwrap(),
                schema_major: SCHEMA_MAJOR_VERSION + 1,
            },
        )
        .await
        .unwrap();
        server.readable().await.unwrap();

        // With Hello already readable, the first poll reaches the write and
        // leaves it pending behind the filler.
        let mut connection = std::pin::pin!(super::handle_connection(server, Arc::clone(&state)));
        tokio::select! {
            biased;
            result = &mut connection => panic!("handshake reply did not block: {result:?}"),
            () = async {} => {}
        }
        state.shutdown.send_replace(true);
        tokio::time::timeout(Duration::from_secs(30), connection)
            .await
            .expect("blocked handshake refusal prevented shutdown")
            .unwrap();
    }

    #[tokio::test]
    async fn shutdown_delivers_a_reply_that_can_be_written_in_full() {
        use tokio::{net::UnixStream, sync::watch};
        use waldo_protocol::{RequestId, ServerMessage};
        use waldo_socket::read_message;

        let (mut client, mut server) = UnixStream::pair().unwrap();
        server.writable().await.unwrap();
        let (_shutdown, mut shutdown) = watch::channel(true);
        let response = super::invalid_request_response(Some(RequestId::new(7)), "invalid request");

        assert!(
            super::write_unless_shutdown(&mut server, &response, &mut shutdown)
                .await
                .unwrap()
        );
        let received: ServerMessage = read_message(&mut client).await.unwrap();
        assert_eq!(received, response);
    }

    #[tokio::test]
    async fn abandoning_a_partial_reply_closes_the_write_half() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};
        use waldo_protocol::RequestId;

        let (mut peer, mut writer) = duplex(32);
        let (begin_shutdown, mut shutdown) = super::watch::channel(false);
        let reply = super::invalid_request_response(Some(RequestId::new(1)), "invalid request");
        {
            let mut write = std::pin::pin!(super::write_unless_shutdown(
                &mut writer,
                &reply,
                &mut shutdown,
            ));
            tokio::select! {
                biased;
                result = &mut write => panic!("reply fit in the buffer: {result:?}"),
                () = async {} => {}
            }
            begin_shutdown.send_replace(true);
            assert!(!write.await.unwrap());
        }

        // Keep the writer alive so only explicit shutdown can make the
        // peer see EOF after the partial reply.
        let mut partial = [0; 32];
        peer.read_exact(&mut partial).await.unwrap();
        let payload_size = u32::from_be_bytes(partial[..4].try_into().unwrap()) as usize;
        assert!(payload_size > partial.len() - 4);
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(30), peer.read_u8())
                .await
                .expect("the write half stayed open")
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::UnexpectedEof
        );
        assert!(writer.write_u8(0).await.is_err());
    }

    mod lease_timing {
        use std::{
            sync::{Arc, Mutex, atomic::Ordering, mpsc},
            time::{Duration, Instant},
        };

        use tokio::sync::oneshot;
        use waldo_controller::ObservationGrounding;
        use waldo_niri::{InspectionError, NiriSnapshot, SessionInspector};
        use waldo_protocol::{
            ActRequest, ClientMessage, ConnectionId, DesktopId, DesktopSelector, ErrorCode,
            HandoverRequest, LogicalPoint, LogicalRect, ObserveRequest, OutputId, OutputState,
            OutputTransform, PrepareLaunchRequest, QueryRequest, RequestId, ServerMessage,
            SourceSelector, StopReason,
        };
        use waldo_screencopy::{Capture, CaptureError, ScreenCapturer};

        use super::super::{DesktopBackends, NoPrivateDesktops, ServiceState, dispatch};
        use super::stop_order::{ReleaseCount, TestHost, backends};

        const IDLE_TIMEOUT: Duration = Duration::from_secs(600);

        type BackendGate = Mutex<Option<(oneshot::Sender<()>, mpsc::Receiver<()>)>>;

        fn wait_at_gate(gate: &BackendGate) {
            if let Some((entered, resume)) = gate.lock().unwrap().take() {
                entered.send(()).unwrap();
                resume.recv_timeout(Duration::from_secs(30)).unwrap();
            }
        }

        struct OutputInspector(OutputState, Arc<BackendGate>);

        impl SessionInspector for OutputInspector {
            fn inspect(&self, _include_windows: bool) -> Result<NiriSnapshot, InspectionError> {
                wait_at_gate(&self.1);
                let mut snapshot = NiriSnapshot::unavailable("fixture");
                snapshot.outputs.push(self.0.clone());
                Ok(snapshot)
            }
        }

        struct HeldCapture {
            gate: BackendGate,
        }

        impl ScreenCapturer for HeldCapture {
            fn available(&self) -> bool {
                true
            }

            fn capture_output(&self, _output: &str) -> Result<Capture, CaptureError> {
                wait_at_gate(&self.gate);
                Ok(Capture {
                    png: b"fixture".to_vec(),
                    width: 640,
                    height: 480,
                    captured_at_unix_ms: 1,
                })
            }

            fn capture_region(
                &self,
                output: &str,
                _x: i32,
                _y: i32,
                _width: i32,
                _height: i32,
            ) -> Result<Capture, CaptureError> {
                self.capture_output(output)
            }
        }

        async fn cited_act(
            capturer: Option<HeldCapture>,
            cited_output: &str,
            grounding_gate: Arc<BackendGate>,
        ) -> (ServiceState, ConnectionId, DesktopId, ClientMessage) {
            let bounds = LogicalRect {
                origin: LogicalPoint { x: 0.0, y: 0.0 },
                width: 640.0,
                height: 480.0,
            };
            let mut backends = DesktopBackends::inspection_only(Arc::new(OutputInspector(
                OutputState {
                    id: OutputId("present".into()),
                    name: "present".into(),
                    logical_bounds: bounds,
                    pixel_size: None,
                    scale: 1.0,
                    transform: OutputTransform::Normal,
                    focused: true,
                },
                grounding_gate,
            )));
            if let Some(capturer) = capturer {
                backends.capturer = Arc::new(capturer);
            }
            let mut state = ServiceState::new(
                IDLE_TIMEOUT,
                backends,
                Arc::new(NoPrivateDesktops::new("test only")),
            );
            state.started_at = Instant::now() - Duration::from_secs(1);

            let mut controller = state.controller.lock().await;
            let driver = controller.connect();
            let desktop = controller.live_desktop();
            let output_id = OutputId(cited_output.into());
            let observation_id = controller
                .record_observation(
                    driver,
                    desktop,
                    ObservationGrounding {
                        source: SourceSelector::Output {
                            output_id: output_id.clone(),
                        },
                        output_id,
                        output_logical_bounds: bounds,
                        observed_logical_bounds: bounds,
                        scale: 1.0,
                        transform: OutputTransform::Normal,
                        focused_window: None,
                        include_accessibility: false,
                        accessibility_window: None,
                        cursor_position: None,
                        frame_fingerprint: 0,
                        application_frame_fingerprint: 0,
                        application_pixels: None,
                    },
                )
                .unwrap();
            drop(controller);
            let request = ClientMessage::Act {
                request_id: RequestId::new(1),
                request: ActRequest {
                    observation_id,
                    actions: Vec::new(),
                    verification: Vec::new(),
                },
            };
            (state, driver, desktop, request)
        }

        #[tokio::test]
        async fn observe_and_query_each_restart_the_drivers_idle_interval() {
            let capturer = HeldCapture {
                gate: Mutex::new(None),
            };
            let gate = Arc::new(Mutex::new(None));
            let (state, driver, desktop, _) =
                cited_act(Some(capturer), "present", gate.clone()).await;
            let observe = ClientMessage::Observe {
                request_id: RequestId::new(2),
                request: ObserveRequest {
                    source: SourceSelector::Output {
                        output_id: OutputId("present".into()),
                    },
                    continue_from: None,
                    include_accessibility: false,
                    accessibility_window: None,
                    desktop: Some(DesktopSelector::Live {}),
                },
            };

            for (request, is_observe) in [(observe, true), (live_query(), false)] {
                let original = state
                    .controller
                    .lock()
                    .await
                    .acquire_driving_lease(desktop, driver, Duration::ZERO)
                    .unwrap();
                let (entered_tx, entered_rx) = oneshot::channel();
                let (resume_tx, resume_rx) = mpsc::channel();
                *gate.lock().unwrap() = Some((entered_tx, resume_rx));
                let before_request = state.elapsed();
                let renewed = || async {
                    !state.controller.lock().await.idle_lease_expired(
                        desktop,
                        before_request + IDLE_TIMEOUT - Duration::from_nanos(1),
                    )
                };
                // The interval has restarted before the request reaches a
                // backend, so the lease cannot lapse while one serves it.
                let (reply, renewed_in_time) =
                    tokio::join!(dispatch(request, &state, driver, 0, None), async {
                        tokio::time::timeout(Duration::from_secs(30), entered_rx)
                            .await
                            .expect("the request did not reach its inspection")
                            .unwrap();
                        let renewed_in_time = renewed().await;
                        resume_tx.send(()).unwrap();
                        renewed_in_time
                    });
                assert!(
                    renewed_in_time,
                    "the lease could lapse while the backend served its driver"
                );
                assert!(renewed().await, "the request did not renew its lease");
                let after_request = state.elapsed();
                if is_observe {
                    assert!(matches!(reply, ServerMessage::Observed { .. }), "{reply:?}");
                } else {
                    let ServerMessage::Queried { result, .. } = reply else {
                        panic!("Query failed: {reply:?}");
                    };
                    assert_eq!(result.driving_session, Some(original.id()));
                }
                let controller = state.controller.lock().await;
                assert_eq!(
                    controller.driving_session(desktop).unwrap().id(),
                    original.id()
                );
                assert!(controller.idle_lease_expired(desktop, after_request + IDLE_TIMEOUT));
            }
        }

        /// The ordinary case: an agent that waits on its private desktop by
        /// looking at it. Each request here either names that desktop or,
        /// naming none, means it.
        #[tokio::test]
        async fn a_request_for_a_private_desktop_keeps_its_drivers_lease() {
            let mut state = ServiceState::new(
                IDLE_TIMEOUT,
                backends(&Arc::default()),
                Arc::new(TestHost::default()),
            );
            state.started_at = Instant::now() - Duration::from_secs(1);
            let (driver, other) = {
                let mut controller = state.controller.lock().await;
                (controller.connect(), controller.connect())
            };
            let private = state
                .select_desktop(Some(DesktopSelector::Private {}), driver)
                .await
                .unwrap()
                .id;
            let live = {
                let mut controller = state.controller.lock().await;
                let live = controller.live_desktop();
                controller
                    .acquire_driving_lease(live, other, Duration::ZERO)
                    .unwrap();
                live
            };

            let named = Some(DesktopSelector::Existing {
                desktop_id: private,
            });
            let request_id = RequestId::new(2);
            let mut requests = Vec::new();
            for desktop in [None, Some(DesktopSelector::Private {}), named] {
                requests.push(ClientMessage::Query {
                    request_id,
                    request: QueryRequest {
                        include_windows: false,
                        desktop,
                    },
                });
                requests.push(ClientMessage::Observe {
                    request_id,
                    request: ObserveRequest {
                        source: SourceSelector::Output {
                            output_id: OutputId("absent".into()),
                        },
                        continue_from: None,
                        include_accessibility: false,
                        accessibility_window: None,
                        desktop,
                    },
                });
            }
            requests.push(ClientMessage::PrepareLaunch {
                request_id,
                request: PrepareLaunchRequest {
                    desktop_id: private,
                },
            });
            // Handovers refused before any clean-up, to a client that is
            // not connected.
            for desktop in [None, named] {
                requests.push(ClientMessage::Handover {
                    request_id,
                    request: HandoverRequest {
                        target: ConnectionId::new(99),
                        desktop,
                    },
                });
            }

            for request in requests {
                state
                    .controller
                    .lock()
                    .await
                    .acquire_driving_lease(private, driver, Duration::ZERO)
                    .unwrap();
                dispatch(request.clone(), &state, driver, 0, None).await;

                let controller = state.controller.lock().await;
                assert!(controller.driving_session(private).is_some());
                assert!(
                    !controller.idle_lease_expired(private, IDLE_TIMEOUT),
                    "{request:?} left its lease to lapse"
                );
                assert!(
                    controller.idle_lease_expired(live, IDLE_TIMEOUT),
                    "{request:?} renewed another desktop's lease"
                );
            }
        }

        #[tokio::test]
        async fn a_request_after_the_deadline_does_not_keep_an_expired_lease() {
            // Nothing sweeps this service, so the lease that has run out is
            // still in place when its driver's request comes.
            let releases = Arc::new(ReleaseCount::default());
            let mut state = ServiceState::new(
                IDLE_TIMEOUT,
                backends(&releases),
                Arc::new(NoPrivateDesktops::new("test only")),
            );
            state.started_at = Instant::now() - IDLE_TIMEOUT;
            let driver = {
                let mut controller = state.controller.lock().await;
                let driver = controller.connect();
                let live = controller.live_desktop();
                controller
                    .acquire_driving_lease(live, driver, Duration::ZERO)
                    .unwrap();
                driver
            };

            let reply = dispatch(live_query(), &state, driver, 0, None).await;
            let ServerMessage::Queried { result, .. } = reply else {
                panic!("Query failed: {reply:?}");
            };
            assert_eq!(result.driving_session, None);
            assert_eq!(releases.count.load(Ordering::Relaxed), 1);
        }

        #[tokio::test]
        async fn query_renews_only_the_addressed_lease_and_only_for_its_driver() {
            let (state, driver, live, _) = cited_act(None, "present", Arc::default()).await;
            let (reader, private) = {
                let mut controller = state.controller.lock().await;
                let reader = controller.connect();
                let private = controller.open_private_desktop(driver).unwrap();
                for desktop in [live, private] {
                    controller
                        .acquire_driving_lease(desktop, driver, Duration::ZERO)
                        .unwrap();
                }
                (reader, private)
            };

            let reply = dispatch(live_query(), &state, reader, 0, None).await;
            let ServerMessage::Queried { result, .. } = reply else {
                panic!("reader Query failed: {reply:?}");
            };
            assert_eq!(result.driving_connection, Some(driver));
            assert!(
                state
                    .controller
                    .lock()
                    .await
                    .idle_lease_expired(live, IDLE_TIMEOUT)
            );

            let reply = dispatch(live_query(), &state, driver, 0, None).await;
            assert!(matches!(reply, ServerMessage::Queried { .. }), "{reply:?}");
            let controller = state.controller.lock().await;
            assert!(!controller.idle_lease_expired(live, IDLE_TIMEOUT));
            assert!(controller.idle_lease_expired(private, IDLE_TIMEOUT));
        }

        fn live_query() -> ClientMessage {
            ClientMessage::Query {
                request_id: RequestId::new(3),
                request: QueryRequest {
                    include_windows: false,
                    desktop: Some(DesktopSelector::Live {}),
                },
            }
        }

        #[tokio::test]
        async fn refused_grounding_restarts_the_retained_lease_interval() {
            let (entered_tx, entered_rx) = oneshot::channel();
            let (resume_tx, resume_rx) = mpsc::channel();
            let gate = Arc::new(Mutex::new(None));
            let (state, driver, desktop, request) = cited_act(None, "gone", gate.clone()).await;
            *gate.lock().unwrap() = Some((entered_tx, resume_rx));
            let retained = state
                .controller
                .lock()
                .await
                .acquire_driving_lease(desktop, driver, Duration::ZERO)
                .unwrap();

            let (response, before_resume) =
                tokio::join!(dispatch(request, &state, driver, 0, None), async {
                    tokio::time::timeout(Duration::from_secs(30), entered_rx)
                        .await
                        .expect("Act did not reach its grounding inspection")
                        .unwrap();
                    let before_resume = state.elapsed();
                    resume_tx.send(()).unwrap();
                    before_resume
                },);
            assert!(matches!(
                response,
                ServerMessage::Error { error, .. } if error.code == ErrorCode::TargetLost
            ));
            let answered = state.elapsed();

            let mut controller = state.controller.lock().await;
            assert_eq!(
                controller.driving_session(desktop).unwrap().id(),
                retained.id()
            );
            assert!(!controller.idle_lease_expired(
                desktop,
                before_resume + IDLE_TIMEOUT - Duration::from_nanos(1)
            ));
            let expired = controller
                .begin_idle_cleanup(answered + IDLE_TIMEOUT)
                .unwrap();
            assert_eq!(expired.session(), retained.id());
        }

        #[tokio::test]
        async fn idle_interval_starts_after_the_final_capture_returns() {
            let (entered_tx, entered_rx) = oneshot::channel();
            let (resume_tx, resume_rx) = mpsc::channel();
            let (state, driver, desktop, request) = cited_act(
                Some(HeldCapture {
                    gate: Mutex::new(Some((entered_tx, resume_rx))),
                }),
                "present",
                Arc::default(),
            )
            .await;
            let batch = dispatch(request, &state, driver, 0, None);
            let inspect_during_capture = async {
                tokio::time::timeout(Duration::from_secs(30), entered_rx)
                    .await
                    .expect("Act did not reach its final observation")
                    .unwrap();
                let before_resume = state.elapsed();
                let still_protected = !state
                    .controller
                    .lock()
                    .await
                    .idle_lease_expired(desktop, before_resume + IDLE_TIMEOUT);
                resume_tx.send(()).unwrap();
                assert!(
                    still_protected,
                    "idle expiry was allowed during final capture"
                );
                before_resume
            };
            let (response, before_resume) = tokio::join!(batch, inspect_during_capture);
            let ServerMessage::Acted { result, .. } = response else {
                panic!("Act failed: {response:?}");
            };
            assert_eq!(result.stop_reason, StopReason::Completed);
            assert!(result.observation.is_some());
            let answered = state.elapsed();

            let mut controller = state.controller.lock().await;
            assert!(!controller.idle_lease_expired(
                desktop,
                before_resume + IDLE_TIMEOUT - Duration::from_nanos(1)
            ));
            let expired = controller
                .begin_idle_cleanup(answered + IDLE_TIMEOUT)
                .unwrap();
            assert_eq!(expired.session(), result.driving_session);
        }
    }

    mod stop_order {
        use std::{
            future::{Future, poll_fn},
            pin::{Pin, pin},
            sync::{
                Arc, Mutex,
                atomic::{AtomicBool, AtomicUsize, Ordering},
            },
            task::Poll,
            time::{Duration, Instant},
        };

        use tokio::sync::oneshot;
        use waldo_action::{ActionExecution, ActionExecutionFailure, ActionExecutor};
        use waldo_controller::{BackendCleanup, ExecutionToken};
        use waldo_niri::UnavailableInspector;
        use waldo_protocol::{
            Action, BackendCapability, ClientMessage, DesktopSelector, EndDesktopRequest,
            ErrorCode, HandoverRequest, LaunchEnvironment, ProtocolError, ReleasedSession,
            RequestId, ServerMessage, StopRequest,
        };

        use super::super::{
            DesktopBackends, NoPrivateDesktops, PRIVATE_DESKTOP_IDLE_TIMEOUT, PrivateDesktopHost,
            ServiceState, dispatch,
        };
        use crate::desktop::{RunningPrivateDesktop, StoodUpDesktop};

        #[derive(Default)]
        pub(super) struct ReleaseCount {
            pub(super) count: AtomicUsize,
            first_released_at: Mutex<Option<Instant>>,
            input_failure: Option<&'static str>,
            first_restore_failure: Option<&'static str>,
            second_restore_failure: Option<&'static str>,
            /// How many times the backend had restored when it was told to
            /// forget the lease, for each time it was told.
            forgotten_after: Mutex<Vec<usize>>,
        }

        impl ActionExecutor for ReleaseCount {
            fn execute(
                &self,
                _action: &Action,
                _cancellation: &ExecutionToken,
            ) -> Result<ActionExecution, ActionExecutionFailure> {
                unreachable!("these tests hold the execution before it dispatches input")
            }

            fn release_for_lease_end(&self) -> BackendCleanup {
                if self.count.fetch_add(1, Ordering::Relaxed) == 0 {
                    *self.first_released_at.lock().unwrap() = Some(Instant::now());
                    BackendCleanup {
                        pointer: self.input_failure.map(str::to_owned),
                        clipboard_restore: self.first_restore_failure.map(str::to_owned),
                        ..BackendCleanup::default()
                    }
                } else {
                    BackendCleanup {
                        clipboard_restore: self.second_restore_failure.map(str::to_owned),
                        ..BackendCleanup::default()
                    }
                }
            }

            fn forget_ended_lease(&self) {
                self.forgotten_after
                    .lock()
                    .unwrap()
                    .push(self.count.load(Ordering::Relaxed));
            }
        }

        pub(super) fn backends(releases: &Arc<ReleaseCount>) -> DesktopBackends {
            let mut backends =
                DesktopBackends::inspection_only(Arc::new(UnavailableInspector::new("test only")));
            backends.executor = releases.clone();
            backends
        }

        pub(super) struct TestHost {
            releases: Arc<ReleaseCount>,
            running: Arc<AtomicBool>,
        }

        impl Default for TestHost {
            fn default() -> Self {
                Self {
                    releases: Arc::default(),
                    running: Arc::new(AtomicBool::new(true)),
                }
            }
        }

        impl PrivateDesktopHost for TestHost {
            fn capability(&self) -> BackendCapability {
                BackendCapability {
                    available: true,
                    version: None,
                    limitation: None,
                }
            }

            fn stand_up(&self) -> Result<StoodUpDesktop, ProtocolError> {
                Ok(StoodUpDesktop {
                    backends: backends(&self.releases),
                    running: Box::new(TestDesktop(self.running.clone())),
                })
            }
        }

        struct TestDesktop(Arc<AtomicBool>);

        impl RunningPrivateDesktop for TestDesktop {
            fn is_running(&mut self) -> bool {
                self.0.load(Ordering::Relaxed)
            }

            fn launch_environment(&self) -> LaunchEnvironment {
                LaunchEnvironment::default()
            }

            fn adopt_launched(&self, _process: u32) -> std::io::Result<()> {
                Ok(())
            }

            fn end(self: Box<Self>) -> Option<String> {
                None
            }
        }

        fn stop_request() -> ClientMessage {
            ClientMessage::Stop {
                request_id: RequestId::new(1),
                request: StopRequest::default(),
            }
        }

        async fn assert_pending(mut operation: Pin<&mut impl Future>) {
            poll_fn(|cx| {
                assert!(
                    operation.as_mut().poll(cx).is_pending(),
                    "operation completed while execution was still held"
                );
                Poll::Ready(())
            })
            .await;
        }

        async fn assert_stopped(
            response: impl Future<Output = ServerMessage>,
            lease: ReleasedSession,
        ) -> Option<String> {
            let response = tokio::time::timeout(Duration::from_secs(30), response)
                .await
                .expect("Stop did not finish");
            let ServerMessage::Stopped { result, .. } = response else {
                panic!("Stop failed: {response:?}");
            };
            assert_eq!(result.released_sessions, [lease]);
            result.cleanup_limitation
        }

        #[tokio::test]
        async fn handover_reports_cleanup_to_waiters_and_starts_idle_time_after_release() {
            const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
            const INPUT: &str = "a pointer button may still be held";
            const CLIPBOARD: &str = "the clipboard could not be restored";

            const CLIPBOARD_AGAIN: &str = "the clipboard was refused a second time";

            // Whether the desktop closes during the handover, which refuses
            // it, and what the ending that takes over then meets as it tries
            // the clipboard again.
            for (desktop_closes, retry_failure) in
                [(false, None), (true, None), (true, Some(CLIPBOARD_AGAIN))]
            {
                let releases = Arc::new(ReleaseCount {
                    input_failure: Some(INPUT),
                    first_restore_failure: Some(CLIPBOARD),
                    second_restore_failure: retry_failure,
                    ..ReleaseCount::default()
                });
                let state = Arc::new(ServiceState::new(
                    IDLE_TIMEOUT,
                    backends(&Arc::new(ReleaseCount::default())),
                    Arc::new(TestHost {
                        releases: releases.clone(),
                        running: Arc::new(AtomicBool::new(true)),
                    }),
                ));
                let (owner, target) = {
                    let mut controller = state.controller.lock().await;
                    (controller.connect(), controller.connect())
                };
                let desktop_id = state
                    .select_desktop(Some(DesktopSelector::Private {}), owner)
                    .await
                    .unwrap()
                    .id;
                let act = state
                    .controller
                    .lock()
                    .await
                    .begin_execution(desktop_id, owner, state.elapsed())
                    .unwrap();

                let mut handover = pin!(dispatch(
                    ClientMessage::Handover {
                        request_id: RequestId::new(2),
                        request: HandoverRequest {
                            target,
                            desktop: None
                        },
                    },
                    &state,
                    owner,
                    0,
                    None,
                ));
                assert_pending(handover.as_mut()).await;
                assert!(act.cancellation().is_cancelled());

                // Poll the waiter independently so only the completion
                // notification can wake it once the handover finishes.
                let (waiting, wait_started) = oneshot::channel();
                let waiter_state = state.clone();
                let waiter = tokio::spawn(async move {
                    let (request, connection) = if desktop_closes {
                        (
                            ClientMessage::EndDesktop {
                                request_id: RequestId::new(3),
                                request: EndDesktopRequest { desktop_id },
                            },
                            target,
                        )
                    } else {
                        (stop_request(), owner)
                    };
                    let mut ending = pin!(dispatch(request, &waiter_state, connection, 0, None));
                    assert_pending(ending.as_mut()).await;
                    waiting.send(()).unwrap();
                    ending.await
                });
                wait_started.await.unwrap();
                assert_eq!(releases.count.load(Ordering::Relaxed), 0);
                state.finish_execution(owner).await;
                let reply = handover.await;
                let ended = tokio::time::timeout(Duration::from_secs(30), waiter)
                    .await
                    .expect("handover did not wake the other ending")
                    .unwrap();

                if desktop_closes {
                    assert!(matches!(
                        reply,
                        ServerMessage::Error { error, .. }
                            if error.code == ErrorCode::UnknownDesktop
                            && error.message.contains(INPUT) && error.message.contains(CLIPBOARD)
                    ));
                    // The retry's own outcome replaces the first failure to
                    // restore; the input nobody confirmed stays reported.
                    let limitation = match retry_failure {
                        Some(again) => format!("{INPUT}; {again}"),
                        None => INPUT.to_owned(),
                    };
                    let ServerMessage::DesktopEnded { result, .. } = ended else {
                        panic!("EndDesktop failed: {ended:?}");
                    };
                    assert_eq!(result.desktop_id, desktop_id);
                    assert_eq!(result.cleanup_limitation, Some(limitation));
                    assert_eq!(releases.count.load(Ordering::Relaxed), 2);
                    // The refused handover left the clipboard to retry, and
                    // only the ending that followed gave it up.
                    assert_eq!(*releases.forgotten_after.lock().unwrap(), [2]);
                } else {
                    let limitation = format!("{INPUT}; {CLIPBOARD}");
                    let ServerMessage::HandedOver { result, .. } = reply else {
                        panic!("Handover failed: {reply:?}");
                    };
                    assert_eq!(
                        result.cleanup_limitation.as_deref(),
                        Some(limitation.as_str())
                    );
                    assert!(matches!(
                        ended,
                        ServerMessage::Stopped { result, .. }
                            if result.released_sessions == [ReleasedSession {
                                desktop_id,
                                driving_session: act.session().id(),
                            }] && result.cleanup_limitation.as_deref() == Some(limitation.as_str())
                    ));
                    assert_eq!(releases.count.load(Ordering::Relaxed), 1);
                    assert_eq!(*releases.forgotten_after.lock().unwrap(), [1]);
                    let released_at = releases.first_released_at.lock().unwrap().unwrap();
                    let mut controller = state.controller.lock().await;
                    assert!(!controller.idle_lease_expired(
                        desktop_id,
                        released_at.duration_since(state.started_at) + IDLE_TIMEOUT
                            - Duration::from_nanos(1),
                    ));
                    let expired = controller
                        .begin_idle_cleanup(state.elapsed() + IDLE_TIMEOUT)
                        .unwrap();
                    assert_eq!(expired.session(), result.driving_session);
                    assert_eq!(expired.owner(), target);
                }
            }
        }

        #[tokio::test]
        async fn stop_reports_unfinished_cleanup_when_its_desktop_is_already_ending() {
            const LIMITATION: &str = "the clipboard could not be restored";
            let releases = Arc::new(ReleaseCount {
                first_restore_failure: Some(LIMITATION),
                ..ReleaseCount::default()
            });
            let state = ServiceState::new(
                Duration::from_secs(30),
                backends(&Arc::new(ReleaseCount::default())),
                Arc::new(TestHost {
                    releases: releases.clone(),
                    running: Arc::new(AtomicBool::new(true)),
                }),
            );
            let owner = state.controller.lock().await.connect();
            let operator = state.controller.lock().await.connect();
            let desktop_id = state
                .select_desktop(Some(DesktopSelector::Private {}), owner)
                .await
                .unwrap()
                .id;
            let act = state
                .controller
                .lock()
                .await
                .begin_execution(desktop_id, owner, state.elapsed())
                .unwrap();

            let mut end = pin!(dispatch(
                ClientMessage::EndDesktop {
                    request_id: RequestId::new(2),
                    request: EndDesktopRequest { desktop_id },
                },
                &state,
                operator,
                0,
                None,
            ));
            assert_pending(end.as_mut()).await;
            assert!(act.cancellation().is_cancelled());

            // The old desktop is no longer served while its lease still
            // holds cleanup back. A second EndDesktop cannot take it over.
            let repeated_end = dispatch(
                ClientMessage::EndDesktop {
                    request_id: RequestId::new(3),
                    request: EndDesktopRequest { desktop_id },
                },
                &state,
                operator,
                0,
                None,
            )
            .await;
            assert!(matches!(
                repeated_end,
                ServerMessage::Error { error, .. } if error.code == ErrorCode::UnknownDesktop
            ));
            let replacement = state
                .select_desktop(Some(DesktopSelector::Private {}), owner)
                .await
                .unwrap();
            assert_ne!(replacement.id, desktop_id);
            assert!(
                state
                    .controller
                    .lock()
                    .await
                    .desktop_states()
                    .iter()
                    .all(|desktop| desktop.id != desktop_id)
            );

            let mut stop = pin!(dispatch(stop_request(), &state, owner, 0, None));
            assert_pending(stop.as_mut()).await;
            assert_eq!(releases.count.load(Ordering::Relaxed), 0);

            state.finish_execution(owner).await;
            let ended = tokio::time::timeout(Duration::from_secs(30), end)
                .await
                .expect("EndDesktop did not finish");
            assert!(matches!(
                ended,
                ServerMessage::DesktopEnded { result, .. } if result.desktop_id == desktop_id
                    && result.cleanup_limitation.as_deref() == Some(LIMITATION)
            ));
            let limitation = assert_stopped(
                stop,
                ReleasedSession {
                    desktop_id,
                    driving_session: act.session().id(),
                },
            )
            .await;
            assert_eq!(limitation.as_deref(), Some(LIMITATION));
            assert_eq!(releases.count.load(Ordering::Relaxed), 1);
            let repeated_stop = dispatch(stop_request(), &state, owner, 0, None).await;
            assert!(matches!(
                repeated_stop,
                ServerMessage::Stopped { result, .. }
                    if result.released_sessions.is_empty() && result.cleanup_limitation.is_none()
            ));
        }

        #[tokio::test]
        async fn the_sweep_cancels_active_execution_on_a_stopped_desktop() {
            let releases = Arc::new(ReleaseCount::default());
            let running = Arc::new(AtomicBool::new(true));
            let state = ServiceState::new(
                Duration::from_secs(30),
                backends(&Arc::new(ReleaseCount::default())),
                Arc::new(TestHost {
                    releases: releases.clone(),
                    running: running.clone(),
                }),
            );
            let owner = state.controller.lock().await.connect();
            // Act holds this reference until it finishes using the backends.
            let desktop = state
                .select_desktop(Some(DesktopSelector::Private {}), owner)
                .await
                .unwrap();
            let act = state
                .controller
                .lock()
                .await
                .begin_execution(desktop.id, owner, state.elapsed())
                .unwrap();

            running.store(false, Ordering::Relaxed);
            let mut sweep = pin!(state.reap_unused_desktops(PRIVATE_DESKTOP_IDLE_TIMEOUT));
            assert_pending(sweep.as_mut()).await;
            assert!(act.cancellation().is_cancelled());
            assert!(!state.controller.lock().await.serves_desktop(desktop.id));
            assert_eq!(releases.count.load(Ordering::Relaxed), 0);

            state.finish_execution(owner).await;
            drop(desktop);
            tokio::time::timeout(Duration::from_secs(30), sweep)
                .await
                .expect("the desktop sweep did not finish");
            assert_eq!(releases.count.load(Ordering::Relaxed), 1);
        }

        #[tokio::test]
        async fn a_stop_meeting_an_act_that_fails_validation_leaves_the_desktop_drivable() {
            let releases = Arc::new(ReleaseCount::default());
            let state = ServiceState::new(
                Duration::from_secs(30),
                backends(&releases),
                Arc::new(NoPrivateDesktops::new("test only")),
            );
            let (owner, desktop_id, act) = {
                let mut controller = state.controller.lock().await;
                let owner = controller.connect();
                let desktop_id = controller.live_desktop();
                let act = controller
                    .begin_execution(desktop_id, owner, state.elapsed())
                    .unwrap();
                (owner, desktop_id, act)
            };
            let mut stop = pin!(dispatch(stop_request(), &state, owner, 0, None));
            assert_pending(stop.as_mut()).await;
            assert!(act.cancellation().is_cancelled());
            assert_eq!(releases.count.load(Ordering::Relaxed), 0);

            // This is the same abort Act uses when grounding validation fails.
            state.abort_execution(owner, act.acquired_lease()).await;
            let limitation = assert_stopped(
                stop,
                ReleasedSession {
                    desktop_id,
                    driving_session: act.session().id(),
                },
            )
            .await;
            assert_eq!(limitation, None);
            assert_eq!(releases.count.load(Ordering::Relaxed), 1);
            let mut controller = state.controller.lock().await;
            assert!(controller.driving_session(desktop_id).is_none());
            assert!(
                controller
                    .begin_execution(desktop_id, owner, state.elapsed())
                    .is_ok()
            );
        }
    }

    #[tokio::test]
    #[ignore = "requires Niri, Xvfb, AT-SPI and a systemd user manager"]
    async fn idle_reaper_ends_the_desktop_and_its_application() {
        use std::{
            fs,
            io::Write,
            num::NonZeroU64,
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
        .unwrap()
        // The sweep comes round four times in each timeout: here, every second.
        .with_private_desktop_idle_timeout(NonZeroU64::new(4).unwrap());
        let state = Arc::clone(&service.state);
        let owner = state.controller.lock().await.connect();
        let id = state
            .select_desktop(Some(DesktopSelector::Private {}), owner)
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
        let start_deadline = Instant::now() + Duration::from_secs(30);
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

        // The sweep starts with the service. Put the last use past any
        // deadline first, so that the first one finds the desktop unused.
        state.desktops.get(id).unwrap().age_to_idle_deadline();
        let (shutdown, stopped) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(service.run_until(async {
            let _ = stopped.await;
        }));
        let deadline = Instant::now() + Duration::from_secs(30);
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
