//! The single controller authority shared by Waldo's MCP and CLI bindings.

use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    fmt,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use waldo_protocol::{
    ConnectionId, DesktopId, DesktopKind, DesktopState, DrivingSessionId, LogicalRect,
    ObservationId, OutputId, OutputTransform, SourceSelector, WindowId,
};

const MAX_RETAINED_OBSERVATIONS: usize = 256;

/// The largest desktop identifier, the largest integer a JSON client
/// reading numbers as doubles holds exactly.
const MAX_DESKTOP_IDENTIFIER: u64 = (1 << 53) - 1;

/// How many desktops one run of the controller may open.
const DESKTOPS_PER_RUN: u64 = 1 << 32;

/// Where this run's desktop identifiers start: drawn from the operating
/// system's random source, so that an identifier kept across a restart names
/// no desktop rather than whichever one took its number. Nothing is kept
/// between runs and the clock plays no part; two runs share an identifier
/// only if their starts fall within the number of desktops opened, a chance
/// of about one in 2^53 for each desktop.
fn first_desktop_identifier() -> u64 {
    let drawn = getrandom::u64().expect("the operating system's random source is unavailable");
    drawn % (MAX_DESKTOP_IDENTIFIER - DESKTOPS_PER_RUN) + 1
}

/// Desktop facts whose stability determines whether a planned action is safe.
#[derive(Clone, Debug, PartialEq)]
pub struct ObservationGrounding {
    pub source: SourceSelector,
    pub output_id: OutputId,
    pub output_logical_bounds: LogicalRect,
    pub observed_logical_bounds: LogicalRect,
    pub scale: f64,
    pub transform: OutputTransform,
    pub focused_window: Option<WindowId>,
    /// Whether the observation requested an AT-SPI semantic overlay.
    pub include_accessibility: bool,
    pub cursor_position: Option<waldo_protocol::LogicalPoint>,
    /// Cursor-inclusive fingerprint used for continuation and cursor-only evidence.
    pub frame_fingerprint: u64,
    /// Cursor-free fingerprint used for application-state change predicates.
    pub application_frame_fingerprint: u64,
}

/// Cooperative cancellation shared with one currently executing action batch.
#[derive(Clone, Debug)]
pub struct ExecutionToken {
    cancelled: Arc<AtomicBool>,
    session: DrivingSessionId,
    owner: ConnectionId,
}

impl ExecutionToken {
    fn new(session: DrivingSession) -> Self {
        Self {
            cancelled: Arc::new(AtomicBool::new(false)),
            session: session.id,
            owner: session.owner,
        }
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    /// Returns the non-resumable driving session which authorised this batch.
    pub const fn driving_session(&self) -> DrivingSessionId {
        self.session
    }

    /// Returns the controller connection which owns this batch.
    pub const fn owner(&self) -> ConnectionId {
        self.owner
    }
}

/// Authority reserved atomically for one action batch.
#[derive(Clone, Debug)]
pub struct ExecutionAuthority {
    session: DrivingSession,
    cancellation: ExecutionToken,
    acquired_lease: bool,
}

impl ExecutionAuthority {
    pub const fn session(&self) -> DrivingSession {
        self.session
    }

    pub fn cancellation(&self) -> &ExecutionToken {
        &self.cancellation
    }

    pub const fn acquired_lease(&self) -> bool {
        self.acquired_lease
    }
}

#[derive(Clone, Debug, PartialEq)]
struct RetainedObservation {
    owner: ConnectionId,
    desktop: DesktopId,
    grounding: ObservationGrounding,
}

/// What the controller keeps for one desktop: whom it was stood up for, and
/// the single driving lease it admits. Each desktop's lease is independent
/// of every other's, so one driver per desktop is the whole exclusion rule.
#[derive(Debug)]
struct DesktopSlot {
    kind: DesktopKind,
    owner: Option<ConnectionId>,
    driving_session: Option<DrivingSession>,
    active_execution: Option<(ConnectionId, ExecutionToken)>,
    cleanup_in_progress: Option<ConnectionId>,
}

impl DesktopSlot {
    fn new(kind: DesktopKind, owner: Option<ConnectionId>) -> Self {
        Self {
            kind,
            owner,
            driving_session: None,
            active_execution: None,
            cleanup_in_progress: None,
        }
    }

    fn driven_by(&self, connection: ConnectionId) -> bool {
        self.driving_session
            .is_some_and(|session| session.owner == connection)
    }

    fn executing_for(&self, connection: ConnectionId) -> bool {
        self.active_execution
            .as_ref()
            .is_some_and(|(owner, _)| *owner == connection)
    }

    fn cancel_active_execution(&self) {
        if let Some((_, token)) = &self.active_execution {
            token.cancel();
        }
    }

    /// Ends the lease outright: the batch is cancelled and no cleanup
    /// exclusion is left behind.
    fn release(&mut self) {
        self.cancel_active_execution();
        self.driving_session = None;
        self.cleanup_in_progress = None;
    }
}

/// The controller's word that one desktop's backends may be restored: held
/// input released, virtual devices torn down, preserved state put back.
///
/// Restoring a desktop interrupts whoever is driving it, so it is done only
/// at the end of a lease and only under one of these, which the controller
/// hands out for a lease it has checked and is retaining as an exclusion:
/// until the lease is ended no batch starts on the desktop and nobody else
/// acquires it. A caller holding no lease gets no grant and so has nothing
/// it may restore. The grant names its lease and is neither copied nor
/// built outside the controller.
#[derive(Debug)]
#[must_use = "a retained lease excludes every driver until it is ended or the cleanup abandoned"]
pub struct SessionCleanup {
    desktop: DesktopId,
    session: DrivingSession,
}

impl SessionCleanup {
    /// The desktop whose backends this grant covers, and no other.
    pub const fn desktop(&self) -> DesktopId {
        self.desktop
    }

    /// The connection whose lease is ending. Its batch has to have stopped
    /// touching the backends before they are restored.
    pub const fn owner(&self) -> ConnectionId {
        self.session.owner
    }

    /// The driving session that is ending.
    pub const fn session(&self) -> DrivingSessionId {
        self.session.id
    }
}

/// The controller-owned state for one period of driving authority over one
/// desktop.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DrivingSession {
    id: DrivingSessionId,
    owner: ConnectionId,
    last_activity: Duration,
}

impl DrivingSession {
    /// Returns the identity of this non-resumable driving session.
    pub const fn id(self) -> DrivingSessionId {
        self.id
    }

    /// Returns the connection that currently owns the driving lease.
    pub const fn owner(self) -> ConnectionId {
        self.owner
    }
}

/// A controller connection or driving-lease operation was refused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LeaseError {
    /// The supplied connection is no longer attached to this controller.
    UnknownConnection(ConnectionId),
    /// The controller serves no desktop under this identifier.
    UnknownDesktop(DesktopId),
    /// The live desktop is the operator's and cannot be closed.
    LiveDesktop,
    /// Another connection currently owns the desktop's exclusive driving lease.
    HeldBy(ConnectionId),
    /// No connection currently owns the driving lease.
    NoActiveLease,
    /// The operation came from a connected client that does not own the lease.
    NotOwner { owner: ConnectionId },
    /// The owning connection already has a batch in flight.
    ExecutionInProgress,
    /// Backend cleanup is retaining the old lease as an exclusion boundary.
    CleanupInProgress,
}

impl fmt::Display for LeaseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownConnection(connection) => {
                write!(
                    formatter,
                    "unknown controller connection {}",
                    connection.get()
                )
            }
            Self::UnknownDesktop(desktop) => {
                write!(formatter, "unknown desktop {}", desktop.get())
            }
            Self::LiveDesktop => formatter.write_str("the live desktop cannot be closed"),
            Self::HeldBy(owner) => {
                write!(
                    formatter,
                    "the driving lease is held by connection {}",
                    owner.get()
                )
            }
            Self::NoActiveLease => formatter.write_str("there is no active driving lease"),
            Self::NotOwner { owner } => {
                write!(
                    formatter,
                    "the driving lease is owned by connection {}",
                    owner.get()
                )
            }
            Self::ExecutionInProgress => {
                formatter.write_str("the driving connection already has an action batch in flight")
            }
            Self::CleanupInProgress => formatter
                .write_str("the previous driving session is still completing backend cleanup"),
        }
    }
}

impl Error for LeaseError {}

/// The session-scoped authority shared by every Waldo binding.
///
/// Read-only clients need only remain connected. Mutation first acquires the
/// driving lease of the desktop it targets, which is bound to the specific
/// connection rather than the logical client identity. Every desktop — the
/// live one, opened with the controller, and each private one opened for a
/// connection — has exactly one lease, and the leases never interact: a
/// connection may drive several desktops, and a desktop has one driver.
#[derive(Debug)]
pub struct Controller {
    idle_timeout: Duration,
    next_connection: u64,
    next_driving_session: u64,
    next_observation: u64,
    next_desktop: u64,
    connections: BTreeSet<ConnectionId>,
    live_desktop: DesktopId,
    desktops: BTreeMap<DesktopId, DesktopSlot>,
    observations: BTreeMap<ObservationId, RetainedObservation>,
}

impl Controller {
    /// Creates a controller serving the live desktop, with the configured
    /// driving-lease idle timeout.
    pub fn new(idle_timeout: Duration) -> Self {
        let mut controller = Self {
            idle_timeout,
            next_connection: 1,
            next_driving_session: 1,
            next_observation: 1,
            next_desktop: first_desktop_identifier(),
            connections: BTreeSet::new(),
            live_desktop: DesktopId::new(0),
            desktops: BTreeMap::new(),
            observations: BTreeMap::new(),
        };
        controller.live_desktop = controller.open_desktop(DesktopKind::Live, None);
        controller
    }

    /// The operator's live desktop, served for as long as the controller runs.
    pub const fn live_desktop(&self) -> DesktopId {
        self.live_desktop
    }

    /// Opens the record and lease of a private desktop stood up for `owner`.
    pub fn open_private_desktop(&mut self, owner: ConnectionId) -> Result<DesktopId, LeaseError> {
        self.require_connection(owner)?;
        Ok(self.open_desktop(DesktopKind::Private, Some(owner)))
    }

    /// The private desktop stood up for this connection, while it is open.
    pub fn private_desktop_of(&self, owner: ConnectionId) -> Option<DesktopId> {
        self.desktops
            .iter()
            .find(|(_, slot)| slot.kind == DesktopKind::Private && slot.owner == Some(owner))
            .map(|(desktop, _)| *desktop)
    }

    /// Forgets a private desktop: its lease ends, any batch on it is
    /// cancelled, and no observation of it grounds a later action. The
    /// caller releases the desktop's held input before calling this, as for
    /// any other end of a lease.
    pub fn close_private_desktop(&mut self, desktop: DesktopId) -> Result<(), LeaseError> {
        if desktop == self.live_desktop {
            return Err(LeaseError::LiveDesktop);
        }
        let slot = self
            .desktops
            .remove(&desktop)
            .ok_or(LeaseError::UnknownDesktop(desktop))?;
        slot.cancel_active_execution();
        self.observations
            .retain(|_, observation| observation.desktop != desktop);
        Ok(())
    }

    /// Reports whether the controller serves a desktop under this identifier.
    pub fn serves_desktop(&self, desktop: DesktopId) -> bool {
        self.desktops.contains_key(&desktop)
    }

    /// Every desktop the controller serves, with its owner and lease.
    pub fn desktop_states(&self) -> Vec<DesktopState> {
        self.desktops
            .iter()
            .map(|(desktop, slot)| DesktopState {
                id: *desktop,
                kind: slot.kind,
                owner: slot.owner,
                driving_session: slot.driving_session.map(|session| session.id),
                driving_connection: slot.driving_session.map(|session| session.owner),
            })
            .collect()
    }

    /// The desktops whose lease this connection holds.
    pub fn desktops_driven_by(&self, connection: ConnectionId) -> Vec<DesktopId> {
        self.desktops
            .iter()
            .filter(|(_, slot)| slot.driven_by(connection))
            .map(|(desktop, _)| *desktop)
            .collect()
    }

    /// Attaches a client and returns a fresh connection identity.
    pub fn connect(&mut self) -> ConnectionId {
        let connection = ConnectionId::new(self.take_connection_sequence());
        self.connections.insert(connection);
        connection
    }

    /// Reports whether the connection is still attached to this controller.
    pub fn is_connected(&self, connection: ConnectionId) -> bool {
        self.connections.contains(&connection)
    }

    /// Disconnects a client and releases any driving authority bound to it.
    pub fn disconnect(&mut self, connection: ConnectionId) -> Result<(), LeaseError> {
        if !self.connections.remove(&connection) {
            return Err(LeaseError::UnknownConnection(connection));
        }

        // A private desktop outlives its owner's connection; only the
        // leases the connection held end with it.
        for slot in self.desktops.values_mut() {
            if slot.driven_by(connection) {
                slot.release();
            }
        }
        Ok(())
    }

    /// Returns a desktop's current driving session for read-only inspection.
    pub fn driving_session(&self, desktop: DesktopId) -> Option<DrivingSession> {
        self.desktops
            .get(&desktop)
            .and_then(|slot| slot.driving_session)
    }

    /// Records the safety-relevant facts behind a fresh observation of one
    /// desktop.
    pub fn record_observation(
        &mut self,
        owner: ConnectionId,
        desktop: DesktopId,
        grounding: ObservationGrounding,
    ) -> ObservationId {
        let sequence = self.next_observation;
        self.next_observation = self
            .next_observation
            .checked_add(1)
            .expect("observation identifier space exhausted");
        let id = ObservationId::new(sequence);
        self.observations.insert(
            id,
            RetainedObservation {
                owner,
                desktop,
                grounding,
            },
        );
        if self.observations.len() > MAX_RETAINED_OBSERVATIONS {
            let oldest = *self
                .observations
                .first_key_value()
                .expect("an over-capacity observation ledger is non-empty")
                .0;
            self.observations.remove(&oldest);
        }
        id
    }

    /// Returns the facts originally attached to a retained observation.
    pub fn observation(
        &self,
        owner: ConnectionId,
        id: ObservationId,
    ) -> Option<&ObservationGrounding> {
        self.observations
            .get(&id)
            .filter(|observation| observation.owner == owner)
            .map(|observation| &observation.grounding)
    }

    /// A retained observation, only when it was taken on `desktop`. Evidence
    /// a batch compares against — a frame it waits on or verifies against —
    /// is looked up this way, since one source selector can name an output
    /// on two desktops.
    pub fn observation_on(
        &self,
        owner: ConnectionId,
        desktop: DesktopId,
        id: ObservationId,
    ) -> Option<&ObservationGrounding> {
        self.observations
            .get(&id)
            .filter(|observation| observation.owner == owner && observation.desktop == desktop)
            .map(|observation| &observation.grounding)
    }

    /// The desktop a retained observation was taken on, which is the desktop
    /// a batch citing it runs on.
    pub fn observation_desktop(&self, owner: ConnectionId, id: ObservationId) -> Option<DesktopId> {
        self.observations
            .get(&id)
            .filter(|observation| observation.owner == owner)
            .map(|observation| observation.desktop)
    }

    /// Atomically acquires or refreshes a desktop's lease for a mutating
    /// operation.
    pub fn acquire_driving_lease(
        &mut self,
        desktop: DesktopId,
        connection: ConnectionId,
        now: Duration,
    ) -> Result<DrivingSession, LeaseError> {
        self.require_connection(connection)?;
        let slot = self.slot(desktop)?;
        if slot.cleanup_in_progress.is_some() {
            return Err(LeaseError::CleanupInProgress);
        }

        if let Some(session) = slot.driving_session {
            if session.owner != connection {
                return Err(LeaseError::HeldBy(session.owner));
            }

            // A subsequent action from the current driver is activity, not a
            // second lease acquisition. Keep the same session identity.
            let refreshed = DrivingSession {
                last_activity: now,
                ..session
            };
            self.slot_mut(desktop)?.driving_session = Some(refreshed);
            return Ok(refreshed);
        }

        let session = DrivingSession {
            id: DrivingSessionId::new(self.take_driving_session_sequence()),
            owner: connection,
            last_activity: now,
        };
        self.slot_mut(desktop)?.driving_session = Some(session);
        Ok(session)
    }

    /// Atomically acquires a desktop's authority and marks one cancellable
    /// batch in flight. A connection has one batch in flight at a time,
    /// whichever desktop it runs on.
    pub fn begin_execution(
        &mut self,
        desktop: DesktopId,
        connection: ConnectionId,
        now: Duration,
    ) -> Result<ExecutionAuthority, LeaseError> {
        self.require_connection(connection)?;
        let slot = self.slot(desktop)?;
        if slot.active_execution.is_some() || self.execution_in_progress(connection) {
            return Err(LeaseError::ExecutionInProgress);
        }
        if slot.cleanup_in_progress.is_some() {
            return Err(LeaseError::CleanupInProgress);
        }
        let acquired_lease = slot.driving_session.is_none();
        let session = self.acquire_driving_lease(desktop, connection, now)?;
        let token = ExecutionToken::new(session);
        self.slot_mut(desktop)?.active_execution = Some((connection, token.clone()));
        Ok(ExecutionAuthority {
            session,
            cancellation: token,
            acquired_lease,
        })
    }

    /// Clears the in-flight marker after the batch has stopped touching backends.
    pub fn finish_execution(&mut self, connection: ConnectionId) {
        for slot in self.desktops.values_mut() {
            if slot.executing_for(connection) {
                slot.active_execution = None;
            }
        }
    }

    pub fn execution_in_progress(&self, connection: ConnectionId) -> bool {
        self.desktops
            .values()
            .any(|slot| slot.executing_for(connection))
    }

    /// Cancels the owner's active batch on a desktop while retaining its
    /// lease for cleanup, and grants that cleanup. Refused for a connection
    /// that does not hold the desktop's lease.
    pub fn begin_session_cleanup(
        &mut self,
        desktop: DesktopId,
        connection: ConnectionId,
    ) -> Result<SessionCleanup, LeaseError> {
        self.require_connection(connection)?;
        let session = self
            .slot(desktop)?
            .driving_session
            .ok_or(LeaseError::NoActiveLease)?;
        if session.owner != connection {
            return Err(LeaseError::NotOwner {
                owner: session.owner,
            });
        }
        self.begin_lease_cleanup(desktop)
            .ok_or(LeaseError::NoActiveLease)
    }

    /// Starts the cleanup that Stop performs: one grant for each desktop the
    /// connection drives, with every batch of its own cancelled. A
    /// connection that drives nothing is granted nothing, so its Stop
    /// reaches no backend, whoever else is driving.
    pub fn begin_stop(
        &mut self,
        connection: ConnectionId,
    ) -> Result<Vec<SessionCleanup>, LeaseError> {
        self.require_connection(connection)?;
        Ok(self
            .desktops_driven_by(connection)
            .into_iter()
            .filter_map(|desktop| self.begin_lease_cleanup(desktop))
            .collect())
    }

    /// Starts cleanup of whichever lease a desktop has, for an end the
    /// controller itself decides: the desktop is being closed, or the
    /// controller is shutting down. `None` means the desktop has no driver,
    /// and so nothing held to release.
    pub fn begin_lease_cleanup(&mut self, desktop: DesktopId) -> Option<SessionCleanup> {
        let slot = self.desktops.get_mut(&desktop)?;
        let session = slot.driving_session?;
        slot.cancel_active_execution();
        slot.cleanup_in_progress = Some(session.owner);
        Some(SessionCleanup { desktop, session })
    }

    /// Ends a session cleanup that will not be followed by a handover or stop,
    /// so the retained lease can execute again and idle expiry resumes.
    pub fn abandon_session_cleanup(&mut self, desktop: DesktopId, connection: ConnectionId) {
        if let Some(slot) = self.desktops.get_mut(&desktop)
            && slot.cleanup_in_progress == Some(connection)
        {
            slot.cleanup_in_progress = None;
        }
    }

    /// Rolls back provisional authority when pre-dispatch validation fails.
    pub fn abort_execution(&mut self, connection: ConnectionId, release_lease: bool) {
        for slot in self.desktops.values_mut() {
            if slot.executing_for(connection) {
                slot.cancel_active_execution();
                slot.active_execution = None;
                if release_lease && slot.driven_by(connection) {
                    slot.driving_session = None;
                }
            }
        }
    }

    /// Revokes all session authority before the controller service terminates.
    pub fn terminate(&mut self) {
        for slot in self.desktops.values_mut() {
            slot.release();
        }
        self.connections.clear();
    }

    /// Reports expiry without releasing the lease which excludes cleanup races.
    pub fn idle_lease_expired(&self, desktop: DesktopId, now: Duration) -> bool {
        self.desktops.get(&desktop).is_some_and(|slot| {
            slot.active_execution.is_none()
                && slot.cleanup_in_progress.is_none()
                && slot.driving_session.is_some_and(|session| {
                    now.saturating_sub(session.last_activity) >= self.idle_timeout
                })
        })
    }

    /// Starts idle cleanup of one expired lease, retaining it as an
    /// exclusion, and grants that cleanup. Each call takes one expired
    /// lease; `None` means none is left.
    pub fn begin_idle_cleanup(&mut self, now: Duration) -> Option<SessionCleanup> {
        let desktop = self
            .desktops
            .keys()
            .copied()
            .find(|desktop| self.idle_lease_expired(*desktop, now))?;
        self.begin_lease_cleanup(desktop)
    }

    /// Stops a desktop's driving session when requested by its owner.
    pub fn stop(&mut self, desktop: DesktopId, connection: ConnectionId) -> Result<(), LeaseError> {
        self.require_connection(connection)?;
        let slot = self.slot_mut(desktop)?;
        let session = slot.driving_session.ok_or(LeaseError::NoActiveLease)?;
        if session.owner != connection {
            return Err(LeaseError::NotOwner {
                owner: session.owner,
            });
        }

        slot.release();
        Ok(())
    }

    /// Explicitly transfers a desktop's driving authority to another
    /// connected client.
    ///
    /// Handover starts a new session. The previous session identity must never
    /// authorise later actions, even when the target connected with the same
    /// logical client identity.
    pub fn handover(
        &mut self,
        desktop: DesktopId,
        owner: ConnectionId,
        target: ConnectionId,
        now: Duration,
    ) -> Result<DrivingSession, LeaseError> {
        // Validated again here because the target can disconnect while the
        // old session's backend cleanup runs.
        self.validate_handover(desktop, owner, target)?;

        let transferred = DrivingSession {
            id: DrivingSessionId::new(self.take_driving_session_sequence()),
            owner: target,
            last_activity: now,
        };
        let slot = self.slot_mut(desktop)?;
        slot.release();
        slot.driving_session = Some(transferred);
        Ok(transferred)
    }

    /// Validates a handover before backend cleanup runs under the old lease.
    pub fn validate_handover(
        &self,
        desktop: DesktopId,
        owner: ConnectionId,
        target: ConnectionId,
    ) -> Result<(), LeaseError> {
        self.require_connection(owner)?;
        self.require_connection(target)?;
        let current = self
            .slot(desktop)?
            .driving_session
            .ok_or(LeaseError::NoActiveLease)?;
        if current.owner != owner {
            return Err(LeaseError::NotOwner {
                owner: current.owner,
            });
        }
        Ok(())
    }

    fn require_connection(&self, connection: ConnectionId) -> Result<(), LeaseError> {
        if self.is_connected(connection) {
            Ok(())
        } else {
            Err(LeaseError::UnknownConnection(connection))
        }
    }

    fn slot(&self, desktop: DesktopId) -> Result<&DesktopSlot, LeaseError> {
        self.desktops
            .get(&desktop)
            .ok_or(LeaseError::UnknownDesktop(desktop))
    }

    fn slot_mut(&mut self, desktop: DesktopId) -> Result<&mut DesktopSlot, LeaseError> {
        self.desktops
            .get_mut(&desktop)
            .ok_or(LeaseError::UnknownDesktop(desktop))
    }

    fn open_desktop(&mut self, kind: DesktopKind, owner: Option<ConnectionId>) -> DesktopId {
        let desktop = DesktopId::new(self.next_desktop);
        self.next_desktop = self
            .next_desktop
            .checked_add(1)
            .filter(|next| *next <= MAX_DESKTOP_IDENTIFIER)
            .expect("desktop identifier space exhausted");
        self.desktops.insert(desktop, DesktopSlot::new(kind, owner));
        desktop
    }

    fn take_connection_sequence(&mut self) -> u64 {
        let sequence = self.next_connection;
        self.next_connection = self
            .next_connection
            .checked_add(1)
            .expect("controller connection identifier space exhausted");
        sequence
    }

    fn take_driving_session_sequence(&mut self) -> u64 {
        let sequence = self.next_driving_session;
        self.next_driving_session = self
            .next_driving_session
            .checked_add(1)
            .expect("driving session identifier space exhausted");
        sequence
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use waldo_protocol::ConnectionId;

    use super::{Controller, LeaseError, MAX_RETAINED_OBSERVATIONS, ObservationGrounding};

    const IDLE_TIMEOUT: Duration = Duration::from_secs(30);

    fn grounding(output: &str) -> ObservationGrounding {
        ObservationGrounding {
            source: waldo_protocol::SourceSelector::Output {
                output_id: waldo_protocol::OutputId(output.into()),
            },
            output_id: waldo_protocol::OutputId(output.into()),
            output_logical_bounds: waldo_protocol::LogicalRect {
                origin: waldo_protocol::LogicalPoint { x: 0.0, y: 0.0 },
                width: 1920.0,
                height: 1080.0,
            },
            observed_logical_bounds: waldo_protocol::LogicalRect {
                origin: waldo_protocol::LogicalPoint { x: 0.0, y: 0.0 },
                width: 1920.0,
                height: 1080.0,
            },
            scale: 1.0,
            transform: waldo_protocol::OutputTransform::Normal,
            focused_window: None,
            include_accessibility: false,
            cursor_position: None,
            frame_fingerprint: 0,
            application_frame_fingerprint: 0,
        }
    }

    #[test]
    fn desktop_identifiers_from_an_earlier_run_name_no_desktop() {
        // Runs started back to back, as a clock set back or held still
        // would leave them, still draw unrelated identifiers.
        let mut earlier = Controller::new(IDLE_TIMEOUT);
        let owner = earlier.connect();
        let mut issued = vec![earlier.live_desktop()];
        for _ in 0..3 {
            issued.push(earlier.open_private_desktop(owner).unwrap());
        }
        assert!(issued.windows(2).all(|pair| pair[0] < pair[1]));

        let mut later = Controller::new(IDLE_TIMEOUT);
        let owner = later.connect();
        later.open_private_desktop(owner).unwrap();

        for desktop in &issued {
            assert!(
                !later
                    .desktop_states()
                    .iter()
                    .any(|state| state.id == *desktop)
            );
        }
        for state in later.desktop_states() {
            assert!(state.id.get() <= super::MAX_DESKTOP_IDENTIFIER);
        }
    }

    #[test]
    fn read_only_connections_coexist_without_a_driving_lease() {
        let mut controller = Controller::new(IDLE_TIMEOUT);
        let live = controller.live_desktop();

        let first = controller.connect();
        let second = controller.connect();

        assert!(controller.is_connected(first));
        assert!(controller.is_connected(second));
        assert_eq!(controller.driving_session(live), None);
    }

    #[test]
    fn first_mutating_connection_acquires_the_exclusive_lease() {
        let mut controller = Controller::new(IDLE_TIMEOUT);
        let live = controller.live_desktop();
        let mcp = controller.connect();
        let cli = controller.connect();

        let session = controller
            .acquire_driving_lease(live, mcp, Duration::ZERO)
            .expect("the first driver should acquire the lease");

        assert_eq!(session.owner(), mcp);
        assert_eq!(controller.driving_session(live), Some(session));
        assert_eq!(
            controller.acquire_driving_lease(live, cli, Duration::ZERO),
            Err(LeaseError::HeldBy(mcp))
        );
    }

    #[test]
    fn disconnect_releases_the_driving_lease() {
        let mut controller = Controller::new(IDLE_TIMEOUT);
        let live = controller.live_desktop();
        let mcp = controller.connect();
        controller
            .acquire_driving_lease(live, mcp, Duration::ZERO)
            .unwrap();

        controller.disconnect(mcp).unwrap();

        assert_eq!(controller.driving_session(live), None);
    }

    #[test]
    fn reconnecting_the_same_client_does_not_restore_its_lease() {
        let mut controller = Controller::new(IDLE_TIMEOUT);
        let live = controller.live_desktop();
        let original = controller.connect();
        controller
            .acquire_driving_lease(live, original, Duration::ZERO)
            .unwrap();
        controller.disconnect(original).unwrap();

        let replacement = controller.connect();

        assert_ne!(replacement, original);
        assert_eq!(controller.driving_session(live), None);
    }

    #[test]
    fn idle_expiry_releases_the_lease_at_the_timeout_boundary() {
        let mut controller = Controller::new(IDLE_TIMEOUT);
        let live = controller.live_desktop();
        let mcp = controller.connect();
        controller
            .acquire_driving_lease(live, mcp, Duration::from_secs(5))
            .unwrap();

        assert!(
            controller
                .begin_idle_cleanup(Duration::from_secs(34))
                .is_none()
        );
        let cleanup = controller
            .begin_idle_cleanup(Duration::from_secs(35))
            .unwrap();
        assert_eq!((cleanup.desktop(), cleanup.owner()), (live, mcp));
        assert!(controller.stop(live, mcp).is_ok());
        assert_eq!(controller.driving_session(live), None);
    }

    #[test]
    fn only_the_owner_can_stop_the_driving_session() {
        let mut controller = Controller::new(IDLE_TIMEOUT);
        let live = controller.live_desktop();
        let mcp = controller.connect();
        let observer = controller.connect();
        controller
            .acquire_driving_lease(live, mcp, Duration::ZERO)
            .unwrap();

        assert_eq!(
            controller.stop(live, observer),
            Err(LeaseError::NotOwner { owner: mcp })
        );
        assert_eq!(controller.driving_session(live).unwrap().owner(), mcp);
        assert!(controller.stop(live, mcp).is_ok());
        assert_eq!(controller.driving_session(live), None);
    }

    #[test]
    fn explicit_handover_transfers_the_lease_to_a_connected_client() {
        let mut controller = Controller::new(IDLE_TIMEOUT);
        let live = controller.live_desktop();
        let mcp = controller.connect();
        let cli = controller.connect();
        let original = controller
            .acquire_driving_lease(live, mcp, Duration::ZERO)
            .unwrap();

        let transferred = controller
            .handover(live, mcp, cli, Duration::from_secs(1))
            .unwrap();

        assert_ne!(transferred.id(), original.id());
        assert_eq!(transferred.owner(), cli);
        assert_eq!(controller.driving_session(live), Some(transferred));
    }

    #[test]
    fn repeated_actions_refresh_the_existing_session() {
        let mut controller = Controller::new(IDLE_TIMEOUT);
        let live = controller.live_desktop();
        let mcp = controller.connect();
        let original = controller
            .acquire_driving_lease(live, mcp, Duration::ZERO)
            .unwrap();

        let refreshed = controller
            .acquire_driving_lease(live, mcp, Duration::from_secs(20))
            .unwrap();

        assert_eq!(refreshed.id(), original.id());
        assert!(
            controller
                .begin_idle_cleanup(Duration::from_secs(49))
                .is_none()
        );
        let cleanup = controller
            .begin_idle_cleanup(Duration::from_secs(50))
            .unwrap();
        assert_eq!((cleanup.desktop(), cleanup.owner()), (live, mcp));
    }

    #[test]
    fn stop_cancels_the_owners_in_flight_execution() {
        let mut controller = Controller::new(IDLE_TIMEOUT);
        let live = controller.live_desktop();
        let owner = controller.connect();
        let authority = controller
            .begin_execution(live, owner, Duration::ZERO)
            .unwrap();
        let token = authority.cancellation().clone();

        controller.stop(live, owner).unwrap();

        assert!(token.is_cancelled());
        assert_eq!(controller.driving_session(live), None);
    }

    #[test]
    fn session_cleanup_retains_exclusion_until_backend_restoration_finishes() {
        let mut controller = Controller::new(IDLE_TIMEOUT);
        let live = controller.live_desktop();
        let owner = controller.connect();
        let competitor = controller.connect();
        let authority = controller
            .begin_execution(live, owner, Duration::ZERO)
            .unwrap();

        let _cleanup = controller.begin_session_cleanup(live, owner).unwrap();

        assert!(authority.cancellation().is_cancelled());
        assert!(matches!(
            controller.begin_execution(live, competitor, Duration::from_secs(1)),
            Err(LeaseError::ExecutionInProgress | LeaseError::HeldBy(_))
        ));
        controller.finish_execution(owner);
        assert!(matches!(
            controller.begin_execution(live, competitor, Duration::from_secs(1)),
            Err(LeaseError::CleanupInProgress)
        ));
        assert!(matches!(
            controller.begin_execution(live, owner, Duration::from_secs(1)),
            Err(LeaseError::CleanupInProgress)
        ));
        controller.stop(live, owner).unwrap();
        assert!(
            controller
                .begin_execution(live, competitor, Duration::from_secs(1))
                .is_ok()
        );
    }

    #[test]
    fn stop_is_granted_cleanup_of_the_callers_own_leases_and_no_other() {
        let mut controller = Controller::new(IDLE_TIMEOUT);
        let live = controller.live_desktop();
        let driver = controller.connect();
        let reader = controller.connect();
        let private = controller.open_private_desktop(driver).unwrap();
        let session = controller
            .acquire_driving_lease(live, driver, Duration::ZERO)
            .unwrap();
        let batch = controller
            .begin_execution(private, driver, Duration::ZERO)
            .unwrap();

        // A connection that drives nothing has nothing it may restore, and
        // its Stop disturbs neither the lease nor the batch of another.
        assert!(controller.begin_stop(reader).unwrap().is_empty());
        assert!(!batch.cancellation().is_cancelled());
        assert!(
            controller
                .acquire_driving_lease(live, driver, Duration::ZERO)
                .is_ok()
        );

        let granted = controller.begin_stop(driver).unwrap();
        assert_eq!(
            granted
                .iter()
                .map(|cleanup| (cleanup.desktop(), cleanup.owner()))
                .collect::<Vec<_>>(),
            [(live, driver), (private, driver)]
        );
        assert_eq!(granted[0].session(), session.id());
        assert!(batch.cancellation().is_cancelled());
        assert_eq!(
            controller.acquire_driving_lease(live, reader, Duration::ZERO),
            Err(LeaseError::CleanupInProgress)
        );
        assert_eq!(
            controller.begin_stop(ConnectionId::new(99)).unwrap_err(),
            LeaseError::UnknownConnection(ConnectionId::new(99))
        );
    }

    #[test]
    fn an_undriven_desktop_grants_no_cleanup() {
        let mut controller = Controller::new(IDLE_TIMEOUT);
        let live = controller.live_desktop();
        let reader = controller.connect();

        assert!(controller.begin_lease_cleanup(live).is_none());
        assert_eq!(
            controller.begin_session_cleanup(live, reader).unwrap_err(),
            LeaseError::NoActiveLease
        );
        assert!(
            controller
                .acquire_driving_lease(live, reader, Duration::ZERO)
                .is_ok()
        );
    }

    #[test]
    fn idle_expiry_can_be_detected_without_releasing_cleanup_exclusion() {
        let mut controller = Controller::new(IDLE_TIMEOUT);
        let live = controller.live_desktop();
        let owner = controller.connect();
        let competitor = controller.connect();
        controller
            .acquire_driving_lease(live, owner, Duration::ZERO)
            .unwrap();

        let cleanup = controller.begin_idle_cleanup(IDLE_TIMEOUT).unwrap();
        assert_eq!((cleanup.desktop(), cleanup.owner()), (live, owner));
        assert!(matches!(
            controller.begin_execution(live, competitor, IDLE_TIMEOUT),
            Err(LeaseError::CleanupInProgress)
        ));
        assert!(matches!(
            controller.begin_execution(live, owner, IDLE_TIMEOUT),
            Err(LeaseError::CleanupInProgress)
        ));
        controller.stop(live, owner).unwrap();
        assert!(
            controller
                .acquire_driving_lease(live, competitor, IDLE_TIMEOUT)
                .is_ok()
        );
    }

    #[test]
    fn handover_cannot_authorise_the_target_until_old_session_cleanup_finishes() {
        let mut controller = Controller::new(IDLE_TIMEOUT);
        let live = controller.live_desktop();
        let owner = controller.connect();
        let target = controller.connect();
        controller
            .acquire_driving_lease(live, owner, Duration::ZERO)
            .unwrap();
        controller.validate_handover(live, owner, target).unwrap();
        let _cleanup = controller.begin_session_cleanup(live, owner).unwrap();

        assert!(matches!(
            controller.begin_execution(live, owner, Duration::from_secs(1)),
            Err(LeaseError::CleanupInProgress)
        ));
        assert!(matches!(
            controller.begin_execution(live, target, Duration::from_secs(1)),
            Err(LeaseError::CleanupInProgress)
        ));

        controller
            .handover(live, owner, target, Duration::from_secs(1))
            .unwrap();
        assert!(
            controller
                .begin_execution(live, target, Duration::from_secs(1))
                .is_ok()
        );
    }

    #[test]
    fn abandoned_cleanup_lets_the_retained_lease_execute_and_expire() {
        let mut controller = Controller::new(IDLE_TIMEOUT);
        let live = controller.live_desktop();
        let owner = controller.connect();
        let other = controller.connect();
        controller
            .acquire_driving_lease(live, owner, Duration::ZERO)
            .unwrap();
        let _cleanup = controller.begin_session_cleanup(live, owner).unwrap();
        assert!(!controller.idle_lease_expired(live, IDLE_TIMEOUT));

        controller.abandon_session_cleanup(live, other);
        assert!(matches!(
            controller.begin_execution(live, owner, Duration::ZERO),
            Err(LeaseError::CleanupInProgress)
        ));

        controller.abandon_session_cleanup(live, owner);
        assert!(controller.idle_lease_expired(live, IDLE_TIMEOUT));
        assert!(
            controller
                .begin_execution(live, owner, Duration::ZERO)
                .is_ok()
        );
    }

    #[test]
    fn cancelled_execution_must_quiesce_before_another_batch_begins() {
        let mut controller = Controller::new(IDLE_TIMEOUT);
        let live = controller.live_desktop();
        let owner = controller.connect();
        let next = controller.connect();
        controller
            .begin_execution(live, owner, Duration::ZERO)
            .unwrap();
        controller.stop(live, owner).unwrap();

        assert!(matches!(
            controller.begin_execution(live, next, Duration::from_secs(1)),
            Err(LeaseError::ExecutionInProgress)
        ));

        controller.finish_execution(owner);
        assert!(
            controller
                .begin_execution(live, next, Duration::from_secs(2))
                .is_ok()
        );
    }

    #[test]
    fn termination_cancels_execution_and_forgets_all_connections() {
        let mut controller = Controller::new(IDLE_TIMEOUT);
        let live = controller.live_desktop();
        let owner = controller.connect();
        let authority = controller
            .begin_execution(live, owner, Duration::ZERO)
            .unwrap();
        let token = authority.cancellation().clone();

        controller.terminate();

        assert!(token.is_cancelled());
        assert!(!controller.is_connected(owner));
        assert_eq!(controller.driving_session(live), None);
    }

    #[test]
    fn a_second_batch_cannot_interleave_with_the_first() {
        let mut controller = Controller::new(IDLE_TIMEOUT);
        let live = controller.live_desktop();
        let owner = controller.connect();
        controller
            .begin_execution(live, owner, Duration::ZERO)
            .unwrap();

        assert!(matches!(
            controller.begin_execution(live, owner, Duration::from_secs(1)),
            Err(LeaseError::ExecutionInProgress)
        ));
    }

    #[test]
    fn failed_validation_rolls_back_only_a_newly_acquired_lease() {
        let mut controller = Controller::new(IDLE_TIMEOUT);
        let live = controller.live_desktop();
        let owner = controller.connect();
        let authority = controller
            .begin_execution(live, owner, Duration::ZERO)
            .unwrap();
        assert!(authority.acquired_lease());

        controller.abort_execution(owner, authority.acquired_lease());
        assert_eq!(controller.driving_session(live), None);

        controller
            .acquire_driving_lease(live, owner, Duration::from_secs(1))
            .unwrap();
        let authority = controller
            .begin_execution(live, owner, Duration::from_secs(2))
            .unwrap();
        assert!(!authority.acquired_lease());
        controller.abort_execution(owner, authority.acquired_lease());
        assert_eq!(controller.driving_session(live).unwrap().owner(), owner);
    }

    #[test]
    fn disconnected_clients_cannot_mutate_or_stop() {
        let mut controller = Controller::new(IDLE_TIMEOUT);
        let live = controller.live_desktop();
        let missing = ConnectionId::new(99);

        assert_eq!(
            controller.acquire_driving_lease(live, missing, Duration::ZERO),
            Err(LeaseError::UnknownConnection(missing))
        );
        assert_eq!(
            controller.stop(live, missing),
            Err(LeaseError::UnknownConnection(missing))
        );
        assert_eq!(
            controller.disconnect(missing),
            Err(LeaseError::UnknownConnection(missing))
        );
    }

    #[test]
    fn handover_requires_an_owner_an_active_lease_and_a_connected_target() {
        let mut controller = Controller::new(IDLE_TIMEOUT);
        let live = controller.live_desktop();
        let mcp = controller.connect();
        let cli = controller.connect();
        let missing = ConnectionId::new(99);

        assert_eq!(
            controller.handover(live, mcp, cli, Duration::ZERO),
            Err(LeaseError::NoActiveLease)
        );
        controller
            .acquire_driving_lease(live, mcp, Duration::ZERO)
            .unwrap();
        assert_eq!(
            controller.handover(live, cli, mcp, Duration::ZERO),
            Err(LeaseError::NotOwner { owner: mcp })
        );
        assert_eq!(
            controller.handover(live, mcp, missing, Duration::ZERO),
            Err(LeaseError::UnknownConnection(missing))
        );
    }

    #[test]
    fn each_desktop_admits_one_driver_and_the_leases_do_not_interact() {
        let mut controller = Controller::new(IDLE_TIMEOUT);
        let live = controller.live_desktop();
        let first = controller.connect();
        let second = controller.connect();
        let private = controller.open_private_desktop(first).unwrap();

        let on_private = controller
            .acquire_driving_lease(private, first, Duration::ZERO)
            .unwrap();
        let on_live = controller
            .acquire_driving_lease(live, second, Duration::ZERO)
            .unwrap();

        assert_ne!(on_private.id(), on_live.id());
        assert_eq!(
            controller.acquire_driving_lease(private, second, Duration::ZERO),
            Err(LeaseError::HeldBy(first))
        );
        assert_eq!(controller.desktops_driven_by(first), [private]);
        controller.stop(live, second).unwrap();
        assert_eq!(controller.driving_session(private), Some(on_private));
    }

    #[test]
    fn a_private_desktop_outlives_its_owner_and_keeps_no_lease_for_it() {
        let mut controller = Controller::new(IDLE_TIMEOUT);
        let owner = controller.connect();
        let private = controller.open_private_desktop(owner).unwrap();
        controller
            .acquire_driving_lease(private, owner, Duration::ZERO)
            .unwrap();
        assert_eq!(controller.private_desktop_of(owner), Some(private));

        controller.disconnect(owner).unwrap();

        assert!(controller.serves_desktop(private));
        assert_eq!(controller.driving_session(private), None);
        let listed = controller
            .desktop_states()
            .into_iter()
            .find(|state| state.id == private)
            .unwrap();
        assert_eq!(listed.kind, waldo_protocol::DesktopKind::Private);
        assert_eq!(listed.owner, Some(owner));
    }

    #[test]
    fn closing_a_private_desktop_ends_its_batch_and_its_grounding() {
        let mut controller = Controller::new(IDLE_TIMEOUT);
        let live = controller.live_desktop();
        let owner = controller.connect();
        let private = controller.open_private_desktop(owner).unwrap();
        let observed = controller.record_observation(owner, private, grounding("PRIVATE-1"));
        let kept = controller.record_observation(owner, live, grounding("DP-1"));
        let authority = controller
            .begin_execution(private, owner, Duration::ZERO)
            .unwrap();
        assert_eq!(
            controller.observation_desktop(owner, observed),
            Some(private)
        );

        controller.close_private_desktop(private).unwrap();

        assert!(authority.cancellation().is_cancelled());
        assert!(!controller.execution_in_progress(owner));
        assert_eq!(controller.observation(owner, observed), None);
        assert!(controller.observation(owner, kept).is_some());
        assert_eq!(
            controller.acquire_driving_lease(private, owner, Duration::ZERO),
            Err(LeaseError::UnknownDesktop(private))
        );
        assert_eq!(
            controller.close_private_desktop(live),
            Err(LeaseError::LiveDesktop)
        );
    }

    #[test]
    fn observation_identifiers_are_unique_within_the_controller_session() {
        let mut controller = Controller::new(IDLE_TIMEOUT);
        let live = controller.live_desktop();
        let owner = controller.connect();

        let first = controller.record_observation(owner, live, grounding("DP-1"));
        let second = controller.record_observation(owner, live, grounding("DP-2"));

        assert_ne!(first, second);
        assert_eq!(first.get(), 1);
        assert_eq!(second.get(), 2);
        assert_eq!(
            controller.observation(owner, first),
            Some(&grounding("DP-1"))
        );
        assert_eq!(
            controller.observation(owner, second),
            Some(&grounding("DP-2"))
        );
    }

    #[test]
    fn another_connection_cannot_authorise_actions_from_a_guessed_observation_id() {
        let mut controller = Controller::new(IDLE_TIMEOUT);
        let live = controller.live_desktop();
        let observer = controller.connect();
        let other = controller.connect();
        let id = controller.record_observation(observer, live, grounding("DP-1"));

        assert_eq!(controller.observation(other, id), None);
        assert_eq!(
            controller.observation(observer, id),
            Some(&grounding("DP-1"))
        );
    }

    #[test]
    fn observation_ledger_evicts_oldest_grounding_at_its_fixed_bound() {
        let mut controller = Controller::new(IDLE_TIMEOUT);
        let live = controller.live_desktop();
        let owner = controller.connect();
        let oldest = controller.record_observation(owner, live, grounding("oldest"));
        for sequence in 1..=MAX_RETAINED_OBSERVATIONS {
            controller.record_observation(owner, live, grounding(&format!("output-{sequence}")));
        }

        assert_eq!(controller.observation(owner, oldest), None);
        assert_eq!(controller.observations.len(), MAX_RETAINED_OBSERVATIONS);
    }
}
