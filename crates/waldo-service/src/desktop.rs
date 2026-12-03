//! The desktops this controller serves, each with a set of backends of its
//! own.
//!
//! The live desktop is served for as long as the controller runs. A private
//! desktop is stood up for one connection by a [`PrivateDesktopHost`] and
//! served until it is ended. Every request path takes the [`Desktop`] its
//! request resolved to — [`ServiceState::select_desktop`] for Observe, Query
//! and Handover, the cited observation's desktop for Act — and uses that
//! desktop's backends only, so nothing a request does can reach a desktop it
//! did not name.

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
use waldo_controller::{LeaseError, SessionCleanup};
use waldo_endpoints::DesktopEndpoints;
use waldo_niri::{NiriInspector, SessionInspector};
use waldo_private_desktop::{DesktopSpec, PrivateDesktop};
use waldo_protocol::{
    BackendCapability, Capabilities, ConnectionId, DesktopId, DesktopSelector, ErrorCode,
    LaunchEnvironment, ProtocolError,
};
use waldo_screencopy::{ScreenCapturer, Screencopy, UnavailableCapturer};
use waldo_virtual_keyboard::{ActiveLayout, ActiveLayoutSource};

use crate::{
    ServiceError,
    executor::DesktopActionExecutor,
    server::{ServiceState, enable_action_capabilities, enable_capture_capability},
};

/// The backends that still find their desktop through the process
/// environment, which names the live desktop alone. While any is listed
/// here, connecting a backend set to any other desktop is refused: built
/// for a private desktop, such a backend would act on the operator's.
/// A backend leaves this list in the change that gives it the endpoints of
/// the desktop it serves, with its source leaving the list the endpoints
/// crate's test keeps.
const BACKENDS_SERVING_ONLY_THE_LIVE_DESKTOP: &[&str] = &[
    "screen capture",
    "the virtual pointer",
    "the virtual keyboard",
    "the clipboard",
    "accessibility",
    "Niri window and workspace actions",
];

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
        if !BACKENDS_SERVING_ONLY_THE_LIVE_DESKTOP.is_empty() && !endpoints.is_process_environment()
        {
            return Err(ServiceError::BackendsNotAddressable(
                BACKENDS_SERVING_ONLY_THE_LIVE_DESKTOP.join(", "),
            ));
        }
        let inspector: Arc<dyn SessionInspector> = Arc::new(NiriInspector::new(endpoints.clone()));
        let capturer: Arc<dyn ScreenCapturer> = Arc::new(Screencopy);
        let (accessibility, accessibility_failure) = match AccessibilityBackend::initialise() {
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
}

impl NestedDesktops {
    pub(crate) fn new(settings: waldo_settings::Settings, root: PathBuf) -> Self {
        Self {
            settings,
            root,
            next: Mutex::new(1),
        }
    }
}

impl PrivateDesktopHost for NestedDesktops {
    fn capability(&self) -> BackendCapability {
        let limitation = waldo_private_desktop::limitation().or_else(|| {
            (!BACKENDS_SERVING_ONLY_THE_LIVE_DESKTOP.is_empty()).then(|| {
                ServiceError::BackendsNotAddressable(
                    BACKENDS_SERVING_ONLY_THE_LIVE_DESKTOP.join(", "),
                )
                .to_string()
            })
        });
        match limitation {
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
        let running = PrivateDesktop::start(&DesktopSpec::in_directory(directory))
            .map_err(|error| ProtocolError::unsupported_capability(error.to_string()))?;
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
                    "Waldo controller could not inspect desktop {} as it was connected: {error}",
                    id.get()
                );
                Capabilities::unavailable_because(format!(
                    "desktop inspection failed at start-up: {error}"
                ))
            });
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

    /// Releases this desktop's held input, tears down its virtual devices
    /// and restores its preserved state, returning a payload-free reason
    /// when something was left unrestored.
    ///
    /// This is the one place the service restores a desktop's backends, and
    /// it takes the cleanup the controller granted for this desktop's
    /// lease. Every end of a lease follows the same order: the controller
    /// grants the cleanup, the owner's batch stops touching the backends
    /// ([`ServiceState::wait_for_execution`]), the backends are restored
    /// here, and only then does the controller end the lease. A path with
    /// no grant has no lease behind it and restores nothing.
    pub(crate) fn release_held_input(&self, cleanup: &SessionCleanup) -> Option<String> {
        if cleanup.desktop() != self.id {
            return Some(format!(
                "held input on desktop {} was not released: the cleanup was granted for desktop {}",
                self.id.get(),
                cleanup.desktop().get()
            ));
        }
        self.executor.release_all()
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
        *self.0.last_used() = Instant::now();
    }
}

// A desktop survives a long break in an agent's work, but an abandoned one
// does not keep its processes for the rest of the working day.
const PRIVATE_DESKTOP_IDLE_TIMEOUT: Duration = Duration::from_secs(2 * 60 * 60);

/// The live desktop and every private desktop currently served.
pub(crate) struct Desktops {
    live: Arc<Desktop>,
    private: Mutex<BTreeMap<DesktopId, Arc<Desktop>>>,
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
            host,
        }
    }

    pub(crate) fn live(&self) -> Arc<Desktop> {
        Arc::clone(&self.live)
    }

    /// The desktop served under this identifier, if any.
    pub(crate) fn get(&self, desktop: DesktopId) -> Option<Arc<Desktop>> {
        if desktop == self.live.id {
            return Some(self.live());
        }
        self.private_desktops().get(&desktop).map(Arc::clone)
    }

    pub(crate) fn use_desktop(&self, desktop: DesktopId) -> Option<DesktopUse> {
        self.get(desktop).map(DesktopUse)
    }

    fn take_idle(&self, now: Instant, timeout: Duration) -> Vec<Arc<Desktop>> {
        let mut private = self.private_desktops();
        let mut ended = Vec::new();
        private.retain(|_, desktop| {
            // Resolution and removal take the same registry lock. Any
            // request that resolved the desktop holds a reference until
            // it has updated last_used and finished using the backends.
            let idle = Arc::strong_count(desktop) == 1
                && now.saturating_duration_since(*desktop.last_used()) >= timeout;
            if idle {
                ended.push(Arc::clone(desktop));
            }
            !idle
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
    pub(crate) fn private_capability(&self) -> BackendCapability {
        self.host.capability()
    }

    fn private_desktops(&self) -> std::sync::MutexGuard<'_, BTreeMap<DesktopId, Arc<Desktop>>> {
        self.private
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
            // A request naming no desktop is served from the live one. It
            // comes to mean the caller's own private desktop in the change
            // that also takes the schema to its next major version and
            // re-records the saved request documents, because from then on
            // a document that names no desktop is about a different one.
            None | Some(DesktopSelector::Live) => Ok(DesktopUse(self.desktops.live())),
            Some(DesktopSelector::Private) => self.own_private_desktop(connection).await,
            Some(DesktopSelector::Existing { desktop_id }) => self.served_desktop(desktop_id),
        }
    }

    /// The desktop served under an identifier a client supplied.
    pub(crate) fn served_desktop(&self, desktop: DesktopId) -> Result<DesktopUse, ProtocolError> {
        self.desktops
            .use_desktop(desktop)
            .ok_or_else(|| unknown_desktop(desktop))
    }

    /// The private desktop stood up for this connection, standing one up
    /// when it has none. A connection's requests are served one at a time,
    /// so two of them never stand a desktop up for it at once.
    async fn own_private_desktop(
        &self,
        connection: ConnectionId,
    ) -> Result<DesktopUse, ProtocolError> {
        let existing = self
            .controller
            .lock()
            .await
            .private_desktop_of(connection)
            .and_then(|desktop| self.desktops.use_desktop(desktop));
        if let Some(desktop) = existing {
            return Ok(desktop);
        }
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
        self.desktops
            .private_desktops()
            .insert(id, Arc::clone(&desktop));
        Ok(DesktopUse(desktop))
    }

    /// Ends a private desktop with every application launched in it.
    ///
    /// No new request resolves the desktop from here on. A desktop that is
    /// being driven then has its lease ended as any lease is — see
    /// [`Desktop::release_held_input`] — and one that is not has nothing
    /// held. The controller forgets the desktop and its observations, and
    /// only then are its processes ended. Returns a payload-free reason
    /// when something was left behind.
    pub(crate) async fn end_private_desktop(
        &self,
        desktop: DesktopId,
    ) -> Result<Option<String>, ProtocolError> {
        if desktop == self.desktops.live.id {
            return Err(ProtocolError::invalid_request(
                LeaseError::LiveDesktop.to_string(),
            ));
        }
        let ended = self
            .desktops
            .private_desktops()
            .remove(&desktop)
            .ok_or_else(|| unknown_desktop(desktop))?;
        Ok(self.finish_desktop(ended).await)
    }

    pub(crate) async fn cleanup_idle_desktops(&self) {
        for desktop in self
            .desktops
            .take_idle(Instant::now(), PRIVATE_DESKTOP_IDLE_TIMEOUT)
        {
            if let Some(limitation) = self.finish_desktop(desktop).await {
                eprintln!("Waldo controller could not end an idle private desktop: {limitation}");
            }
        }
    }

    async fn finish_desktop(&self, ended: Arc<Desktop>) -> Option<String> {
        let desktop = ended.id;
        let cleanup = self.controller.lock().await.begin_lease_cleanup(desktop);
        let mut limitations = Vec::new();
        if let Some(cleanup) = cleanup {
            self.wait_for_execution(cleanup.owner()).await;
            limitations.extend(ended.release_held_input(&cleanup));
        }
        let _ = self.controller.lock().await.close_private_desktop(desktop);
        let running = ended.running().take();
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
        tokio::task::spawn_blocking(move || {
            let running = desktop.running();
            let Some(running) = running.as_ref() else {
                return Err(ProtocolError::invalid_request(
                    "the live desktop takes a program launched from your own shell; only a private desktop needs its launch environment",
                ));
            };
            running.adopt_launched(launcher).map_err(|error| {
                ProtocolError::backend_failure(
                    format!("place the launcher in the private desktop's process scope: {error}"),
                    false,
                )
            })?;
            Ok(running.launch_environment())
        })
        .await
        .map_err(|error| ProtocolError::internal(error.to_string()))?
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::Arc,
        time::{Duration, Instant},
    };

    use waldo_niri::UnavailableInspector;
    use waldo_protocol::DesktopId;

    use super::{
        Desktop, DesktopBackends, Desktops, NoPrivateDesktops, PRIVATE_DESKTOP_IDLE_TIMEOUT,
    };

    #[test]
    fn a_desktop_survives_use_and_expires_after_the_last_request_finishes() {
        let backends = || {
            DesktopBackends::inspection_only(Arc::new(UnavailableInspector::new("test desktop")))
        };
        let live = DesktopId::new(1);
        let private = DesktopId::new(2);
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
                .take_idle(
                    first_use + PRIVATE_DESKTOP_IDLE_TIMEOUT,
                    PRIVATE_DESKTOP_IDLE_TIMEOUT
                )
                .is_empty()
        );
        let completed = Instant::now();
        drop(in_use);
        assert!(
            desktops
                .take_idle(
                    completed + PRIVATE_DESKTOP_IDLE_TIMEOUT - Duration::from_secs(1),
                    PRIVATE_DESKTOP_IDLE_TIMEOUT
                )
                .is_empty()
        );

        let idle = desktops.take_idle(
            Instant::now() + PRIVATE_DESKTOP_IDLE_TIMEOUT,
            PRIVATE_DESKTOP_IDLE_TIMEOUT,
        );
        assert_eq!(idle.len(), 1);
        assert_eq!(idle[0].id, private);
        assert!(desktops.get(private).is_none());
        assert!(desktops.get(live).is_some());
    }
}
