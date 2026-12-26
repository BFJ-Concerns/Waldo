//! The desktops this controller serves, each with a set of backends of its
//! own.
//!
//! The live desktop is served for as long as the controller runs. A private
//! desktop is stood up for one connection by a [`PrivateDesktopHost`] and
//! served until it is ended. A request naming no desktop is about the
//! caller's private desktop for Observe and Query. Act uses the cited
//! observation's desktop. Handover uses the desktop named by the caller or
//! the sole desktop they drive. Each path uses the resolved [`Desktop`]'s
//! own backends.

use std::{
    collections::BTreeMap,
    fs, io,
    ops::Deref,
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use nix::unistd::Uid;
use waldo_accessibility::AccessibilityBackend;
use waldo_action::{ActionExecutor, UnavailableActionExecutor};
use waldo_controller::{BackendCleanup, LeaseEnding, LeaseError, SessionCleanup};
use waldo_endpoints::DesktopEndpoints;
use waldo_niri::{NiriInspector, SessionInspector};
use waldo_private_desktop::{DesktopSpec, PrivateDesktop, Readiness};
use waldo_protocol::{
    ActionRoute, BackendCapability, Capabilities, ConnectionId, DesktopId, DesktopSelector,
    ErrorCode, LaunchEnvironment, ProtocolError, ReceiptStatus, ServerMessage, StopReason,
};
use waldo_screencopy::{ScreenCapturer, Screencopy, UnavailableCapturer};
use waldo_virtual_keyboard::{ActiveLayout, ActiveLayoutSource};

use crate::{
    ServiceError,
    executor::DesktopActionExecutor,
    server::{ServiceState, enable_action_capabilities, enable_capture_capability},
};

/// Everything needed to see and act on one desktop.
pub struct DesktopBackends {
    pub inspector: Arc<dyn SessionInspector>,
    pub capturer: Arc<dyn ScreenCapturer>,
    pub accessibility: Option<Arc<AccessibilityBackend>>,
    /// Why there is no accessibility backend, when it failed to initialise.
    pub accessibility_failure: Option<String>,
    pub executor: Arc<dyn ActionExecutor>,
}

impl DesktopBackends {
    /// Connects every backend to the desktop reached at `endpoints`.
    pub(crate) fn connect(
        endpoints: &DesktopEndpoints,
        settings: &waldo_settings::Settings,
    ) -> Result<Self, ServiceError> {
        let inspector: Arc<dyn SessionInspector> = Arc::new(NiriInspector::new(endpoints.clone()));
        let capturer: Arc<dyn ScreenCapturer> = Arc::new(Screencopy::new(endpoints.clone()));
        let (accessibility, accessibility_failure) =
            match AccessibilityBackend::initialise(endpoints) {
                Ok(backend) => (Some(Arc::new(backend)), None),
                Err(error) => (
                    None,
                    Some(format!(
                        "AT-SPI backend initialisation failed: {}",
                        error.message
                    )),
                ),
            };
        let layout_endpoints = endpoints.clone();
        let active_layout: ActiveLayoutSource = Arc::new(move || {
            waldo_niri::active_keyboard_layout(&layout_endpoints)
                .map(|layout| ActiveLayout {
                    index: layout.index,
                    name: layout.name,
                })
                .map_err(|error| {
                    ProtocolError::backend_failure(
                        format!("read the active keyboard layout from Niri: {error}"),
                        true,
                    )
                })
        });
        let executor: Arc<dyn ActionExecutor> = Arc::new(DesktopActionExecutor::initialise(
            endpoints,
            Arc::clone(&inspector),
            accessibility.as_ref().map(Arc::clone),
            active_layout,
            settings,
        )?);
        Ok(Self {
            inspector,
            capturer,
            accessibility,
            accessibility_failure,
            executor,
        })
    }

    /// The live desktop: the session this controller was started in.
    pub(crate) fn connect_live(settings: &waldo_settings::Settings) -> Result<Self, ServiceError> {
        Self::connect(&DesktopEndpoints::from_process_environment(), settings)
    }

    /// A desktop that can be inspected and nothing more, for tests of the
    /// controller's transport and lease behaviour.
    pub fn inspection_only(inspector: Arc<dyn SessionInspector>) -> Self {
        Self {
            inspector,
            capturer: Arc::new(UnavailableCapturer),
            accessibility: None,
            accessibility_failure: None,
            executor: Arc::new(UnavailableActionExecutor),
        }
    }
}

/// Stands private desktops up.
///
/// The controller binds one host: the nested-compositor host on a machine
/// that can run one, and in tests a host that hands out fake backends, so
/// that sessions, leases and Query across desktops are provable without a
/// compositor.
pub trait PrivateDesktopHost: Send + Sync {
    /// Whether this host can stand a private desktop up on this machine,
    /// and why not when it cannot. Query reports it as `private_desktop`.
    fn capability(&self) -> BackendCapability;

    /// Stands one private desktop up and returns once it can be observed
    /// and driven. May block for as long as that takes.
    fn stand_up(&self) -> Result<StoodUpDesktop, ProtocolError>;
}

/// A private desktop that has just been stood up.
pub struct StoodUpDesktop {
    pub backends: DesktopBackends,
    pub running: Box<dyn RunningPrivateDesktop>,
}

/// The processes of one private desktop, for as long as it runs.
pub trait RunningPrivateDesktop: Send + Sync {
    /// Whether a launch into this desktop can be given its own X11 display.
    fn x11_capability(&self) -> BackendCapability {
        BackendCapability::unavailable("this private desktop has no X11 display")
    }

    /// Whether the processes needed to serve this desktop are still running.
    fn is_running(&mut self) -> bool {
        true
    }

    /// The environment that places a launched program on this desktop and
    /// gives it no route to any other.
    fn launch_environment(&self) -> LaunchEnvironment;

    /// Records a process launched into this desktop, so that ending the
    /// desktop ends it too.
    fn adopt_launched(&self, process: u32) -> io::Result<()>;

    /// Ends the desktop with every application launched in it. Returns a
    /// payload-free reason when something of it could not be ended.
    fn end(self: Box<Self>) -> Option<String>;
}

impl RunningPrivateDesktop for PrivateDesktop {
    fn x11_capability(&self) -> BackendCapability {
        match self.x11_display() {
            Ok(_) => BackendCapability {
                available: true,
                version: None,
                limitation: None,
            },
            Err(reason) => BackendCapability::unavailable(reason),
        }
    }

    fn is_running(&mut self) -> bool {
        PrivateDesktop::is_running(self)
    }

    fn launch_environment(&self) -> LaunchEnvironment {
        PrivateDesktop::launch_environment(self)
    }

    fn adopt_launched(&self, process: u32) -> io::Result<()> {
        PrivateDesktop::adopt_launched(self, process)
    }

    fn end(self: Box<Self>) -> Option<String> {
        PrivateDesktop::end(*self)
    }
}

/// Stands each private desktop up as a nested compositor beside the live
/// session, in a directory of its own under the controller's.
pub(crate) struct NestedDesktops {
    settings: waldo_settings::Settings,
    /// The directory private desktops are created beneath.
    root: PathBuf,
    next: Mutex<u64>,
    readiness: Readiness,
}

impl NestedDesktops {
    pub(crate) fn new(settings: waldo_settings::Settings, root: PathBuf) -> Self {
        let readiness = Readiness::new();
        readiness.check_in_background();
        Self {
            settings,
            root,
            next: Mutex::new(1),
            readiness,
        }
    }
}

impl PrivateDesktopHost for NestedDesktops {
    fn capability(&self) -> BackendCapability {
        match self.readiness.limitation() {
            Some(limitation) => BackendCapability::unavailable(limitation),
            None => BackendCapability {
                available: true,
                version: None,
                limitation: None,
            },
        }
    }

    fn stand_up(&self) -> Result<StoodUpDesktop, ProtocolError> {
        prepare_desktop_root(&self.root)
            .map_err(|error| ProtocolError::backend_failure(error.to_string(), false))?;
        let directory = {
            let mut next = self
                .next
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let directory = self.root.join(format!("{}-{next}", std::process::id()));
            *next += 1;
            directory
        };
        let started = PrivateDesktop::start(&DesktopSpec::in_directory(directory));
        self.readiness.observe_start(started.as_ref());
        let running =
            started.map_err(|error| ProtocolError::unsupported_capability(error.to_string()))?;
        match DesktopBackends::connect(running.endpoints(), &self.settings) {
            Ok(backends) => Ok(StoodUpDesktop {
                backends,
                running: Box::new(running),
            }),
            Err(error) => {
                let unended = running.end();
                Err(ProtocolError::backend_failure(
                    match unended {
                        Some(unended) => format!("{error}; {unended}"),
                        None => error.to_string(),
                    },
                    false,
                ))
            }
        }
    }
}

fn prepare_desktop_root(root: &Path) -> io::Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(root) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let metadata = fs::symlink_metadata(root)?;
            if metadata.is_dir()
                && metadata.uid() == Uid::effective().as_raw()
                && metadata.mode() & 0o077 == 0
            {
                Ok(())
            } else {
                Err(io::Error::other(format!(
                    "{} is not an owner-only directory",
                    root.display()
                )))
            }
        }
        Err(error) => Err(error),
    }
}

/// A host for a controller bound without one: every request for a private
/// desktop is refused with the reason given.
pub struct NoPrivateDesktops {
    limitation: String,
}

impl NoPrivateDesktops {
    pub fn new(limitation: impl Into<String>) -> Self {
        Self {
            limitation: limitation.into(),
        }
    }
}

impl PrivateDesktopHost for NoPrivateDesktops {
    fn capability(&self) -> BackendCapability {
        BackendCapability::unavailable(self.limitation.clone())
    }

    fn stand_up(&self) -> Result<StoodUpDesktop, ProtocolError> {
        Err(ProtocolError::unsupported_capability(format!(
            "no private desktop can be stood up: {}",
            self.limitation
        )))
    }
}

/// One desktop the controller serves: its identity and its backends.
pub(crate) struct Desktop {
    pub id: DesktopId,
    /// What this desktop's backends could do when they were connected.
    pub capabilities: Capabilities,
    pub inspector: Arc<dyn SessionInspector>,
    pub capturer: Arc<dyn ScreenCapturer>,
    pub accessibility: Option<Arc<AccessibilityBackend>>,
    pub executor: Arc<dyn ActionExecutor>,
    /// The processes of a private desktop until it is ended; always absent
    /// for the live desktop, which Waldo neither starts nor ends.
    running: Mutex<Option<Box<dyn RunningPrivateDesktop>>>,
    last_used: Mutex<Instant>,
}

impl Desktop {
    fn new(
        id: DesktopId,
        backends: DesktopBackends,
        running: Option<Box<dyn RunningPrivateDesktop>>,
    ) -> Self {
        let DesktopBackends {
            inspector,
            capturer,
            accessibility,
            accessibility_failure,
            executor,
        } = backends;
        let mut capabilities = inspector
            .inspect(false)
            .map(|snapshot| snapshot.capabilities)
            .unwrap_or_else(|error| {
                eprintln!(
                    "Waldo controller could not inspect desktop {id} as it was connected: {error}"
                );
                Capabilities::unavailable_because(format!(
                    "desktop inspection failed at start-up: {error}"
                ))
            });
        if let Some(running) = &running {
            capabilities.x11 = running.x11_capability();
        }
        enable_capture_capability(&mut capabilities, capturer.as_ref());
        enable_action_capabilities(&mut capabilities, executor.as_ref());
        if accessibility.is_some() {
            capabilities.accessibility.available = true;
            capabilities.accessibility.version = Some("2".into());
            capabilities.accessibility.limitation = None;
        } else if let Some(failure) = accessibility_failure {
            capabilities.accessibility.available = false;
            capabilities.accessibility.version = None;
            capabilities.accessibility.limitation = Some(failure);
        }
        Self {
            id,
            capabilities,
            inspector,
            capturer,
            accessibility,
            executor,
            running: Mutex::new(running),
            last_used: Mutex::new(Instant::now()),
        }
    }

    fn last_used(&self) -> std::sync::MutexGuard<'_, Instant> {
        self.last_used
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[cfg(test)]
    pub(crate) fn age_to_idle_deadline(&self) {
        *self.last_used() = Instant::now() - PRIVATE_DESKTOP_IDLE_TIMEOUT;
    }

    /// Releases this desktop's held input, tears down its virtual devices
    /// and restores its preserved state, returning a payload-free reason
    /// when something was left unrestored.
    ///
    /// This is the one place the service restores a desktop's backends, and
    /// it takes the cleanup the controller granted for this desktop's
    /// lease. Every end of a lease follows the same order, which
    /// [`ServiceState::end_lease`] carries: the controller grants the
    /// cleanup, the lease's batch stops touching the backends, the backends
    /// are restored here, and only then does the controller end the lease.
    /// A path with no grant has no lease behind it and restores nothing.
    pub(crate) fn release_held_input(&self, cleanup: &SessionCleanup) -> BackendCleanup {
        if cleanup.desktop() != self.id {
            return BackendCleanup {
                other: Some(format!(
                    "held input on desktop {} was not released: the cleanup was granted for desktop {}",
                    self.id,
                    cleanup.desktop()
                )),
                ..BackendCleanup::default()
            };
        }
        let release = || self.executor.release_for_lease_end();
        // A paste that a Stop interrupted can hold this up for seconds, so the
        // runtime is told of it where it has other threads to go on with.
        match tokio::runtime::Handle::try_current().map(|runtime| runtime.runtime_flavor()) {
            Ok(tokio::runtime::RuntimeFlavor::MultiThread) => tokio::task::block_in_place(release),
            _ => release(),
        }
    }

    /// Drops what [`Desktop::release_held_input`] could not restore and kept
    /// to try again. Called under the controller's lock with the end of the
    /// lease itself, so that no batch of the next lease meets it.
    pub(crate) fn forget_ended_lease(&self) {
        self.executor.forget_ended_lease();
    }

    fn prepare_launch(&self, launcher: u32) -> Result<LaunchEnvironment, ProtocolError> {
        let running = self.running();
        let Some(running) = running.as_ref() else {
            return Err(ProtocolError {
                code: ErrorCode::UnknownDesktop,
                message: format!("private desktop {} has ended", self.id),
                retryable: false,
            });
        };
        running.adopt_launched(launcher).map_err(|error| {
            ProtocolError::backend_failure(
                format!("place the launcher in the private desktop's process scope: {error}"),
                false,
            )
        })?;
        Ok(running.launch_environment())
    }

    fn is_running(&self) -> bool {
        self.running()
            .as_mut()
            .is_none_or(|running| running.is_running())
    }

    fn running(&self) -> std::sync::MutexGuard<'_, Option<Box<dyn RunningPrivateDesktop>>> {
        self.running
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Keeps a desktop in use through asynchronous inspection or an action batch.
pub(crate) struct DesktopUse(Arc<Desktop>);

impl Deref for DesktopUse {
    type Target = Desktop;

    fn deref(&self) -> &Desktop {
        &self.0
    }
}

impl Drop for DesktopUse {
    fn drop(&mut self) {
        if self.is_running() {
            *self.last_used() = Instant::now();
        }
    }
}

// A desktop survives a long break in an agent's work, but an abandoned one
// does not keep its processes for the rest of the working day.
pub(crate) const PRIVATE_DESKTOP_IDLE_TIMEOUT: Duration = Duration::from_secs(2 * 60 * 60);

/// What ended a private desktop, for whoever is told that it has gone.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DesktopEnd {
    /// A request for its end, which `waldo end-desktop` sends.
    Requested,
    /// Its compositor or another process it needs stopped.
    Stopped,
    /// Nothing used it for the idle timeout.
    Unused,
    /// The controller is shutting down.
    Shutdown,
}

impl DesktopEnd {
    fn told_of(self, desktop: DesktopId) -> ProtocolError {
        let how = match self {
            Self::Requested => {
                "it was closed on request, with `waldo end-desktop`. If you did not do that, the user may have: tell them, and start another only if they want one"
            }
            Self::Stopped => {
                "its compositor, or another process it needs, stopped running. A new one, which `private` starts, is empty"
            }
            Self::Unused => {
                "Waldo closed it after a long time unused. A new one, which `private` starts, is empty"
            }
            Self::Shutdown => "Waldo is shutting down",
        };
        ProtocolError {
            code: ErrorCode::UnknownDesktop,
            message: format!(
                "private desktop {desktop} has ended, with everything open in it: {how}"
            ),
            retryable: false,
        }
    }
}

/// The live desktop and every private desktop currently served.
pub(crate) struct Desktops {
    live: Arc<Desktop>,
    private: Mutex<BTreeMap<DesktopId, Arc<Desktop>>>,
    /// Private desktops whose end has begun: no request resolves them, but
    /// an ending of their lease still reaches their backends.
    ending: Mutex<BTreeMap<DesktopId, Arc<Desktop>>>,
    /// What ended each private desktop whose end has begun. Kept for the
    /// controller's life, as its code is, which names no later desktop.
    ended: Mutex<BTreeMap<DesktopId, DesktopEnd>>,
    host: Arc<dyn PrivateDesktopHost>,
}

impl Desktops {
    pub(crate) fn new(
        live_id: DesktopId,
        live: DesktopBackends,
        host: Arc<dyn PrivateDesktopHost>,
    ) -> Self {
        Self {
            live: Arc::new(Desktop::new(live_id, live, None)),
            private: Mutex::new(BTreeMap::new()),
            ending: Mutex::new(BTreeMap::new()),
            ended: Mutex::new(BTreeMap::new()),
            host,
        }
    }

    pub(crate) fn live(&self) -> Arc<Desktop> {
        Arc::clone(&self.live)
    }

    /// The desktop under this identifier whose backends a lease ending may
    /// still restore: one served, or one whose end has begun.
    pub(crate) fn get(&self, desktop: DesktopId) -> Option<Arc<Desktop>> {
        self.serving(desktop)
            .or_else(|| self.ending_desktops().get(&desktop).map(Arc::clone))
    }

    /// The desktop a request resolves under this identifier: one served,
    /// whose end has not begun and whose processes still run.
    pub(crate) fn use_desktop(&self, desktop: DesktopId) -> Option<DesktopUse> {
        // Take the reference under the registry lock, so a reaper sees
        // this request as a user until it has finished with the desktop.
        let desktop = self.serving(desktop)?;
        desktop.is_running().then(|| DesktopUse(desktop))
    }

    fn serving(&self, desktop: DesktopId) -> Option<Arc<Desktop>> {
        if desktop == self.live.id {
            return Some(self.live());
        }
        self.private_desktops().get(&desktop).map(Arc::clone)
    }

    /// Moves a private desktop to those ending, so no request resolves it.
    /// Both lists are held for the move, so the ending of a lease that looks
    /// the desktop up meanwhile finds it in one or the other and restores it.
    fn begin_end(&self, desktop: DesktopId, end: DesktopEnd) -> Option<Arc<Desktop>> {
        self.ended_desktops().insert(desktop, end);
        let mut private = self.private_desktops();
        let mut ending = self.ending_desktops();
        let ended = private.remove(&desktop)?;
        ending.insert(desktop, Arc::clone(&ended));
        Some(ended)
    }

    /// Forgets a private desktop whose end is complete.
    fn finish_end(&self, desktop: DesktopId) {
        self.ending_desktops().remove(&desktop);
    }

    fn take_unused(&self, now: Instant, timeout: Duration) -> Vec<Arc<Desktop>> {
        let mut private = self.private_desktops();
        let mut ending = self.ending_desktops();
        let mut ended = Vec::new();
        private.retain(|_, desktop| {
            // A request holds a reference until it finishes and updates
            // last_used. This protects against idle expiry. A stopped
            // desktop begins ending even with an active batch, which the
            // ordered end cancels before cleaning up.
            let stopped = !desktop.is_running();
            let ready_to_end = stopped
                || (Arc::strong_count(desktop) == 1
                    && now.saturating_duration_since(*desktop.last_used()) >= timeout);
            if ready_to_end {
                ended.push(Arc::clone(desktop));
                ending.insert(desktop.id, Arc::clone(desktop));
                let end = if stopped {
                    DesktopEnd::Stopped
                } else {
                    DesktopEnd::Unused
                };
                self.ended_desktops().insert(desktop.id, end);
            }
            !ready_to_end
        });
        ended
    }

    /// Every desktop served, the live one first.
    pub(crate) fn all(&self) -> Vec<Arc<Desktop>> {
        std::iter::once(self.live())
            .chain(self.private_desktops().values().map(Arc::clone))
            .collect()
    }

    /// Whether this machine can run a private desktop, as the host found it.
    pub(crate) async fn private_capability(&self) -> BackendCapability {
        let host = Arc::clone(&self.host);
        tokio::task::spawn_blocking(move || host.capability())
            .await
            .unwrap_or_else(|error| {
                BackendCapability::unavailable(format!("private desktop probe failed: {error}"))
            })
    }

    fn private_desktops(&self) -> std::sync::MutexGuard<'_, BTreeMap<DesktopId, Arc<Desktop>>> {
        self.private
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Why a request about a desktop is refused when nothing serves it:
    /// how it ended, where it did.
    pub(crate) fn gone(&self, desktop: DesktopId) -> ProtocolError {
        self.end_of(desktop)
            .unwrap_or_else(|| unknown_desktop(desktop))
    }

    /// [`Desktops::gone`], for a request that asked for the caller's own
    /// private desktop and not for this one by name. Sent again, it is given
    /// a new desktop.
    fn own_gone(&self, desktop: DesktopId) -> ProtocolError {
        ProtocolError {
            retryable: true,
            ..self.gone(desktop)
        }
    }

    /// How a desktop ended, where this controller ended it or finds it
    /// stopped.
    fn end_of(&self, desktop: DesktopId) -> Option<ProtocolError> {
        let begun = self.ended_desktops().get(&desktop).copied();
        let end = begun.or_else(|| {
            self.serving(desktop)
                .is_some_and(|desktop| !desktop.is_running())
                .then_some(DesktopEnd::Stopped)
        })?;
        Some(end.told_of(desktop))
    }

    /// The answer to a request about `desktop` that failed or was cut short,
    /// saying that the desktop has ended where it has, in place of what its
    /// end made fail. `asked` is how the request chose the desktop: one that
    /// named it is told it is over for good, and one that asked for the
    /// caller's own to ask again, which gives it a new one.
    ///
    /// A batch the end cut short keeps its receipts and carries the end as
    /// its `completion_error`. Input it had sent is no longer `executed`:
    /// the window it went to closed with what it had not yet taken in, and
    /// nothing can show how much that was.
    pub(crate) fn tell_of_end(
        &self,
        desktop: DesktopId,
        asked: Option<DesktopSelector>,
        answer: ServerMessage,
    ) -> ServerMessage {
        let cut_short = match &answer {
            ServerMessage::Error { .. } => true,
            ServerMessage::Acted { result, .. } => result.stop_reason != StopReason::Completed,
            _ => false,
        };
        let Some(mut ended) = cut_short.then(|| self.end_of(desktop)).flatten() else {
            return answer;
        };
        ended.retryable = matches!(asked, None | Some(DesktopSelector::Private {}));
        match answer {
            ServerMessage::Error { request_id, .. } => ServerMessage::Error {
                request_id,
                error: ended,
            },
            ServerMessage::Acted {
                request_id,
                mut result,
            } => {
                for receipt in &mut result.receipts {
                    if receipt.status == ReceiptStatus::Executed
                        && matches!(
                            receipt.route,
                            Some(ActionRoute::VirtualKeyboard | ActionRoute::VirtualPointer)
                        )
                    {
                        receipt.status = ReceiptStatus::Indeterminate;
                        receipt.error = Some(ProtocolError {
                            message: "the input was sent, but its desktop ended before the application was seen to take it all in".to_owned(),
                            ..ended.clone()
                        });
                    }
                }
                result.completion_error = Some(ended);
                ServerMessage::Acted { request_id, result }
            }
            answer => answer,
        }
    }

    fn ended_desktops(&self) -> std::sync::MutexGuard<'_, BTreeMap<DesktopId, DesktopEnd>> {
        self.ended
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn ending_desktops(&self) -> std::sync::MutexGuard<'_, BTreeMap<DesktopId, Arc<Desktop>>> {
        self.ending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

fn unknown_desktop(desktop: DesktopId) -> ProtocolError {
    ProtocolError {
        code: ErrorCode::UnknownDesktop,
        message: LeaseError::UnknownDesktop(desktop).to_string(),
        retryable: false,
    }
}

impl ServiceState {
    /// The desktop a request is about.
    pub(crate) async fn select_desktop(
        &self,
        selector: Option<DesktopSelector>,
        connection: ConnectionId,
    ) -> Result<DesktopUse, ProtocolError> {
        match selector {
            // A session works on a private desktop of its own unless it asks
            // for the live one, so a request naming no desktop is the
            // caller's private desktop.
            None | Some(DesktopSelector::Private {}) => self.own_private_desktop(connection).await,
            Some(DesktopSelector::Live {}) => Ok(DesktopUse(self.desktops.live())),
            Some(DesktopSelector::Existing { desktop_id }) => self.served_desktop(desktop_id),
        }
    }

    /// The desktop served under an identifier a client supplied.
    pub(crate) fn served_desktop(&self, desktop: DesktopId) -> Result<DesktopUse, ProtocolError> {
        self.desktops
            .use_desktop(desktop)
            .ok_or_else(|| self.desktops.gone(desktop))
    }

    /// The private desktop stood up for this connection, standing one up
    /// when it has none. A connection's requests are served one at a time,
    /// so two of them never stand a desktop up for it at once.
    async fn own_private_desktop(
        &self,
        connection: ConnectionId,
    ) -> Result<DesktopUse, ProtocolError> {
        let existing = self.controller.lock().await.private_desktop_of(connection);
        if let Some(id) = existing {
            return self
                .desktops
                .use_desktop(id)
                .ok_or_else(|| self.desktops.own_gone(id));
        }
        self.start_private_desktop(connection).await
    }

    /// Stands up a new private desktop owned by this connection, beside any
    /// it already owns.
    pub(crate) async fn start_private_desktop(
        &self,
        connection: ConnectionId,
    ) -> Result<DesktopUse, ProtocolError> {
        let host = Arc::clone(&self.desktops.host);
        let StoodUpDesktop { backends, running } =
            tokio::task::spawn_blocking(move || host.stand_up())
                .await
                .map_err(|error| ProtocolError::internal(error.to_string()))??;
        let opened = self
            .controller
            .lock()
            .await
            .open_private_desktop(connection);
        let id = match opened {
            Ok(id) => id,
            Err(error) => {
                // The connection closed while its desktop was starting.
                let unended = tokio::task::spawn_blocking(move || running.end()).await;
                if let Ok(Some(unended)) = unended {
                    eprintln!(
                        "Waldo controller could not end an unclaimed private desktop: {unended}"
                    );
                }
                return Err(ProtocolError {
                    code: ErrorCode::UnknownConnection,
                    message: error.to_string(),
                    retryable: false,
                });
            }
        };
        // Connecting a desktop's backends inspects it, which blocks.
        let desktop =
            tokio::task::spawn_blocking(move || Desktop::new(id, backends, Some(running)))
                .await
                .map_err(|error| ProtocolError::internal(error.to_string()))?;
        let desktop = Arc::new(desktop);
        {
            // Registered under the controller's lock, so a desktop whose end
            // began while it was being connected is never served.
            let controller = self.controller.lock().await;
            if controller.serves_desktop(id) {
                self.desktops
                    .private_desktops()
                    .insert(id, Arc::clone(&desktop));
                return Ok(DesktopUse(desktop));
            }
        }
        let running = desktop.running().take();
        if let Some(running) = running
            && let Ok(Some(unended)) = tokio::task::spawn_blocking(move || running.end()).await
        {
            eprintln!(
                "Waldo controller could not end a private desktop ended as it started: {unended}"
            );
        }
        Err(self.desktops.own_gone(id))
    }

    /// Ends a private desktop with every application launched in it.
    ///
    /// The end begins in one step under the controller's lock: no new
    /// request resolves the desktop, no lease, batch or observation is taken
    /// on it, and its batch is cancelled. Its lease is then ended as any
    /// lease is ([`ServiceState::end_lease`]), the controller forgets the
    /// desktop and its observations, and only then are its processes ended.
    /// A desktop whose end has already begun is unknown here. Returns a
    /// payload-free reason when something was left behind.
    pub(crate) async fn end_private_desktop(
        &self,
        desktop: DesktopId,
        end: DesktopEnd,
    ) -> Result<Option<String>, ProtocolError> {
        let (ended, ending) = {
            let mut controller = self.controller.lock().await;
            let ending = controller
                .begin_desktop_end(desktop)
                .map_err(|error| match error {
                    LeaseError::LiveDesktop => ProtocolError::invalid_request(error.to_string()),
                    _ => self.desktops.gone(desktop),
                })?;
            (self.desktops.begin_end(desktop, end), ending)
        };
        Ok(self.finish_desktop(desktop, ended, ending).await)
    }

    /// Ends every private desktop that has gone unused for the idle
    /// timeout or whose processes have stopped, each through the same
    /// ordered end as [`ServiceState::end_private_desktop`].
    pub(crate) async fn reap_unused_desktops(&self, timeout: Duration) {
        let unused = {
            let mut controller = self.controller.lock().await;
            self.desktops
                .take_unused(Instant::now(), timeout)
                .into_iter()
                .map(|desktop| {
                    let ending = controller.begin_desktop_end(desktop.id).ok().flatten();
                    (desktop, ending)
                })
                .collect::<Vec<_>>()
        };
        for (desktop, ending) in unused {
            if let Some(limitation) = self.finish_desktop(desktop.id, Some(desktop), ending).await {
                eprintln!(
                    "Waldo controller could not end an idle or stopped private desktop: {limitation}"
                );
            }
        }
    }

    /// Completes a desktop's end once it has begun: `ended` is the desktop
    /// as served, absent when it was ended before it was registered.
    async fn finish_desktop(
        &self,
        desktop: DesktopId,
        ended: Option<Arc<Desktop>>,
        ending: Option<LeaseEnding>,
    ) -> Option<String> {
        let mut limitations = Vec::new();
        if let Some(ending) = ending {
            limitations.extend(self.end_lease(ending).await);
        }
        let _ = self.controller.lock().await.close_private_desktop(desktop);
        self.desktops.finish_end(desktop);
        let running = ended.and_then(|ended| ended.running().take());
        if let Some(running) = running {
            match tokio::task::spawn_blocking(move || running.end()).await {
                Ok(unended) => limitations.extend(unended),
                Err(error) => limitations.push(format!("ending the desktop failed: {error}")),
            }
        }
        (!limitations.is_empty()).then(|| limitations.join("; "))
    }

    /// The environment that launches a program into a private desktop,
    /// recording `launcher` — the process asking, which becomes that
    /// program — as launched there.
    pub(crate) async fn prepare_launch(
        &self,
        desktop: DesktopId,
        launcher: u32,
    ) -> Result<LaunchEnvironment, ProtocolError> {
        let desktop = self.served_desktop(desktop)?;
        if desktop.id == self.desktops.live.id {
            return Err(ProtocolError::invalid_request(
                "the live desktop takes a program launched from your own shell; only a private desktop needs its launch environment",
            ));
        }
        tokio::task::spawn_blocking(move || desktop.prepare_launch(launcher))
            .await
            .map_err(|error| ProtocolError::internal(error.to_string()))?
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        time::{Duration, Instant},
    };

    use waldo_niri::UnavailableInspector;
    use waldo_protocol::{DesktopId, ErrorCode, LaunchEnvironment};

    use super::{
        Desktop, DesktopBackends, DesktopEnd, Desktops, NoPrivateDesktops,
        PRIVATE_DESKTOP_IDLE_TIMEOUT, RunningPrivateDesktop,
    };

    struct StoppableDesktop(Arc<AtomicBool>);

    impl RunningPrivateDesktop for StoppableDesktop {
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

    #[test]
    fn a_stopped_desktop_is_not_reused_or_kept_alive_by_a_request() {
        let backends = || {
            DesktopBackends::inspection_only(Arc::new(UnavailableInspector::new("test desktop")))
        };
        let live = DesktopId::from_index(1).unwrap();
        let private = DesktopId::from_index(2).unwrap();
        let desktops = Desktops::new(
            live,
            backends(),
            Arc::new(NoPrivateDesktops::new("test host")),
        );
        let running = Arc::new(AtomicBool::new(true));
        let desktop = Desktop::new(
            private,
            backends(),
            Some(Box::new(StoppableDesktop(Arc::clone(&running)))),
        );
        let first_use = *desktop.last_used();
        desktops
            .private_desktops()
            .insert(private, Arc::new(desktop));

        let in_use = desktops.use_desktop(private).unwrap();
        running.store(false, Ordering::Relaxed);
        assert!(desktops.use_desktop(private).is_none());
        let found_stopped = desktops.gone(private);
        assert!(found_stopped.message.contains("stopped running"));
        let ended = desktops.take_unused(Instant::now(), PRIVATE_DESKTOP_IDLE_TIMEOUT);
        assert_eq!(ended.len(), 1);
        assert_eq!(desktops.gone(private), found_stopped);
        drop(in_use);
        assert_eq!(ended[0].id, private);
        assert_eq!(*ended[0].last_used(), first_use);
        assert!(desktops.use_desktop(private).is_none());
        desktops.finish_end(private);
        assert!(desktops.get(private).is_none());
    }

    /// A Stop can end a lease in the moment another connection begins the
    /// end of its desktop, and looks the desktop up to restore it. The end is
    /// held here between its two steps, where the desktop must not have left
    /// the one list without being in the other.
    #[test]
    fn a_desktop_whose_end_begins_is_never_out_of_a_lease_endings_reach() {
        let live = DesktopId::from_index(1).unwrap();
        let private = DesktopId::from_index(2).unwrap();
        let backends = || {
            DesktopBackends::inspection_only(Arc::new(UnavailableInspector::new("test desktop")))
        };
        let desktops = Desktops::new(
            live,
            backends(),
            Arc::new(NoPrivateDesktops::new("test host")),
        );
        desktops
            .private_desktops()
            .insert(private, Arc::new(Desktop::new(private, backends(), None)));

        std::thread::scope(|scope| {
            let ending = desktops.ending_desktops();
            let begun =
                scope.spawn(|| desktops.begin_end(private, DesktopEnd::Requested).is_some());
            let deadline = Instant::now() + Duration::from_secs(5);
            // The end has reached its second step once it holds the list of
            // served desktops, or has taken the desktop out of it.
            let mut held = 0;
            let left_unlisted = loop {
                match desktops.private.try_lock() {
                    Ok(served) if !served.contains_key(&private) => break true,
                    Ok(_) => held = 0,
                    // Held for as long as this looks, not in passing.
                    Err(_) if held == 5 => break false,
                    Err(_) => held += 1,
                }
                if Instant::now() >= deadline {
                    break true;
                }
                std::thread::sleep(Duration::from_millis(1));
            };
            drop(ending);
            assert!(begun.join().unwrap());
            assert!(!left_unlisted, "the desktop was in neither list");
        });
        assert!(desktops.use_desktop(private).is_none());
        assert!(desktops.get(private).is_some());
    }

    #[test]
    fn launch_refuses_a_private_desktop_taken_down_after_lookup() {
        let live = DesktopId::from_index(1).unwrap();
        let private = DesktopId::from_index(2).unwrap();
        let backends = || {
            DesktopBackends::inspection_only(Arc::new(UnavailableInspector::new("test desktop")))
        };
        let desktops = Desktops::new(
            live,
            backends(),
            Arc::new(NoPrivateDesktops::new("test host")),
        );
        let running = Box::new(StoppableDesktop(Arc::new(AtomicBool::new(true))));
        desktops.private_desktops().insert(
            private,
            Arc::new(Desktop::new(private, backends(), Some(running))),
        );

        let resolved = desktops.use_desktop(private).unwrap();
        let ended = desktops.begin_end(private, DesktopEnd::Requested).unwrap();
        drop(ended.running().take());
        let error = resolved.prepare_launch(1).unwrap_err();
        assert_eq!(error.code, ErrorCode::UnknownDesktop);
        assert_eq!(
            error.message,
            format!("private desktop {private} has ended")
        );
    }

    #[test]
    fn a_desktop_survives_use_and_expires_after_the_last_request_finishes() {
        let backends = || {
            DesktopBackends::inspection_only(Arc::new(UnavailableInspector::new("test desktop")))
        };
        let live = DesktopId::from_index(1).unwrap();
        let private = DesktopId::from_index(2).unwrap();
        let desktops = Desktops::new(
            live,
            backends(),
            Arc::new(NoPrivateDesktops::new("test host")),
        );
        let desktop = Desktop::new(private, backends(), None);
        let first_use = *desktop.last_used();
        desktops
            .private_desktops()
            .insert(private, Arc::new(desktop));

        // A request can be active at the time the previous deadline passes.
        let in_use = desktops.use_desktop(private).unwrap();
        assert!(
            desktops
                .take_unused(
                    first_use + PRIVATE_DESKTOP_IDLE_TIMEOUT,
                    PRIVATE_DESKTOP_IDLE_TIMEOUT
                )
                .is_empty()
        );
        let completed = Instant::now();
        drop(in_use);
        assert!(
            desktops
                .take_unused(
                    completed + PRIVATE_DESKTOP_IDLE_TIMEOUT - Duration::from_secs(1),
                    PRIVATE_DESKTOP_IDLE_TIMEOUT
                )
                .is_empty()
        );

        let idle = desktops.take_unused(
            Instant::now() + PRIVATE_DESKTOP_IDLE_TIMEOUT,
            PRIVATE_DESKTOP_IDLE_TIMEOUT,
        );
        assert_eq!(idle.len(), 1);
        assert_eq!(idle[0].id, private);
        // No request resolves an idle desktop once its end has begun, but
        // the ending of its lease still reaches its backends until the end
        // is complete.
        assert!(desktops.use_desktop(private).is_none());
        assert!(desktops.get(private).is_some());
        desktops.finish_end(private);
        assert!(desktops.get(private).is_none());
        assert!(desktops.get(live).is_some());
        assert!(
            desktops
                .gone(private)
                .message
                .contains("after a long time unused")
        );
    }
}
