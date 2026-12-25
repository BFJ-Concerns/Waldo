//! The single controller authority shared by Waldo's MCP and CLI bindings.

use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    fmt,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use waldo_protocol::{
    ConnectionId, DesktopId, DesktopKind, DesktopState, DrivingSessionId, LogicalRect,
    ObservationId, OutputId, OutputTransform, SourceSelector, WindowId,
};

const MAX_RETAINED_OBSERVATIONS: usize = 256;
/// How many of each connection's newest retained observations keep their
/// frame's pixels, whatever other connections observe.
pub const OBSERVATIONS_WITH_PIXELS: usize = 8;

/// The desktop codes one run of the controller has issued, each drawn from
/// the operating system's random source so that a code kept across a
/// restart names no desktop rather than whichever one took it.
///
/// No two desktops of one run share a code: a draw that lands on an issued
/// one moves on to the next free code. Nothing is kept between runs and the
/// clock plays no part, so a code kept from an earlier run names a desktop
/// of a later one only by chance: one in [`DesktopId::CODES`] (268,785) for
/// each desktop the later run serves when the code is given.
#[derive(Debug)]
struct DesktopCodes {
    /// One bit per code, set once the code is issued.
    issued: Vec<u64>,
    count: u32,
}

impl DesktopCodes {
    fn new() -> Self {
        Self {
            issued: vec![0; DesktopId::CODES.div_ceil(64) as usize],
            count: 0,
        }
    }

    /// A code this run has not issued, or `None` once it has issued all.
    fn draw(&mut self) -> Option<DesktopId> {
        if self.count == DesktopId::CODES {
            return None;
        }
        let drawn = getrandom::u32().expect("the operating system's random source is unavailable");
        self.issue_from(drawn)
    }

    /// Issues the code `drawn` lands on, or the next free one after it,
    /// or `None` once every code has been issued.
    fn issue_from(&mut self, drawn: u32) -> Option<DesktopId> {
        if self.count == DesktopId::CODES {
            return None;
        }
        let mut index = drawn % DesktopId::CODES;
        while self.is_issued(index) {
            index = (index + 1) % DesktopId::CODES;
        }
        self.issued[(index / 64) as usize] |= 1 << (index % 64);
        self.count += 1;
        DesktopId::from_index(index)
    }

    fn is_issued(&self, index: u32) -> bool {
        self.issued[(index / 64) as usize] & (1 << (index % 64)) != 0
    }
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
    /// The window the observation named to read elements of, in place of the
    /// focused window. An element of it is acted on whether or not it has
    /// focus.
    pub accessibility_window: Option<WindowId>,
    pub cursor_position: Option<waldo_protocol::LogicalPoint>,
    /// Cursor-inclusive fingerprint used for continuation and cursor-only evidence.
    pub frame_fingerprint: u64,
    /// Cursor-free fingerprint used for application-state change predicates.
    pub application_frame_fingerprint: u64,
    /// The cursor-free frame's pixels, which tell a text caret's blink from a
    /// change. Only a connection's [`OBSERVATIONS_WITH_PIXELS`] newest
    /// retained observations keep them, and only while it stays connected;
    /// any other holds `None`.
    pub application_pixels: Option<FramePixels>,
}

/// A frame's pixels as a PNG, shared rather than copied.
#[derive(Clone, PartialEq, Eq)]
pub struct FramePixels(Arc<[u8]>);

impl FramePixels {
    pub fn new(png: Arc<[u8]>) -> Self {
        Self(png)
    }

    /// The PNG.
    pub fn png(&self) -> Arc<[u8]> {
        Arc::clone(&self.0)
    }
}

impl fmt::Debug for FramePixels {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "FramePixels({} bytes)", self.0.len())
    }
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
    /// How many desktops this run opened before this one, which orders the
    /// listing: codes are drawn at random and say nothing of it.
    opened: u64,
    kind: DesktopKind,
    owner: Option<ConnectionId>,
    driving_session: Option<DrivingSession>,
    active_execution: Option<(ConnectionId, ExecutionToken)>,
    /// The lease whose ending is under way. Exactly one [`SessionCleanup`]
    /// exists for it, and only consuming that grant clears this, so a second
    /// ending of the same lease waits for the first instead of starting over.
    ending: Option<DrivingSessionId>,
    /// Shared by the cleanup grant and its waiters. Retained if a refused
    /// handover leaves the same lease in place.
    cleanup_outcome: Option<CleanupOutcome>,
    /// What cleanup has left undone so far, carried while a refused
    /// handover keeps the same lease in place.
    unresolved: UnresolvedCleanup,
    /// What lapsed leases left undone, each report once, until a later
    /// driver of the desktop is told of it.
    left_by_lapse: Vec<String>,
    /// The desktop's own end has begun: it takes no new lease, batch or
    /// observation, and is closed once its lease has ended.
    closing: bool,
}

impl DesktopSlot {
    fn new(opened: u64, kind: DesktopKind, owner: Option<ConnectionId>) -> Self {
        Self {
            opened,
            kind,
            owner,
            driving_session: None,
            active_execution: None,
            ending: None,
            cleanup_outcome: None,
            unresolved: UnresolvedCleanup::default(),
            left_by_lapse: Vec::new(),
            closing: false,
        }
    }

    fn ending_session(&self) -> Option<DrivingSession> {
        self.driving_session
            .filter(|session| self.ending == Some(session.id))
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

    fn finish_execution(&mut self, now: Duration) {
        if let Some((_, token)) = self.active_execution.take()
            && let Some(session) = &mut self.driving_session
            && session.id == token.driving_session()
        {
            session.last_activity = now;
        }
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
        self.ending = None;
        self.cleanup_outcome = None;
        self.unresolved = UnresolvedCleanup::default();
    }

    fn leave_report(&mut self, limitation: String) {
        if !self.left_by_lapse.contains(&limitation) {
            self.left_by_lapse.push(limitation);
        }
    }

    /// Starts the ending of this desktop's lease, or names the ending
    /// already under way. `None` means the desktop has no lease.
    fn begin_ending(&mut self, desktop: DesktopId) -> Option<LeaseEnding> {
        let session = self.driving_session?;
        let outcome = self
            .cleanup_outcome
            .get_or_insert_with(|| CleanupOutcome(Arc::default()))
            .clone();
        if self.ending == Some(session.id) {
            return Some(LeaseEnding::Underway {
                desktop,
                session: session.id,
                outcome,
            });
        }
        self.cancel_active_execution();
        self.ending = Some(session.id);
        Some(LeaseEnding::Granted(SessionCleanup {
            desktop,
            session,
            outcome,
            unresolved: std::mem::take(&mut self.unresolved),
        }))
    }
}

/// Payload-free reports from a single cleanup attempt. Input devices are
/// torn down even on release failure. Clipboard restoration can retry
/// with the snapshot still held by the backend.
#[derive(Debug, Default)]
pub struct BackendCleanup {
    pub pointer: Option<String>,
    pub keyboard: Option<String>,
    /// A clipboard left as it was that no later attempt can put right:
    /// the saved contents were given up, or the backend's own record of them
    /// could not be read.
    pub clipboard: Option<String>,
    /// A failed restoration for which the clipboard backend kept the snapshot
    /// and can try again while the lease lasts.
    pub clipboard_restore: Option<String>,
    /// A failure from an executor that does not separate its backends.
    pub other: Option<String>,
}

impl BackendCleanup {
    pub fn limitation(&self) -> Option<String> {
        let limitations: Vec<&str> = [
            &self.pointer,
            &self.keyboard,
            &self.clipboard,
            &self.clipboard_restore,
            &self.other,
        ]
        .into_iter()
        .filter_map(Option::as_deref)
        .collect();
        (!limitations.is_empty()).then(|| limitations.join("; "))
    }
}

/// What every cleanup attempt of one lease has left undone.
#[derive(Debug, Default)]
struct UnresolvedCleanup {
    /// Each report that no later attempt can settle, in the order met. A
    /// backend can fail in one way at a refused handover and in another at
    /// the next ending, and both hold; the same words again add nothing.
    lasting: Vec<String>,
    /// The latest attempt's failure to restore a clipboard that can still
    /// be restored.
    clipboard_restore: Option<String>,
}

impl UnresolvedCleanup {
    fn add(&mut self, attempt: BackendCleanup) {
        let BackendCleanup {
            pointer,
            keyboard,
            clipboard,
            clipboard_restore,
            other,
        } = attempt;
        for report in [pointer, keyboard, clipboard, other].into_iter().flatten() {
            if !self.lasting.contains(&report) {
                self.lasting.push(report);
            }
        }
        self.clipboard_restore = clipboard_restore;
    }

    fn limitation(&self) -> Option<String> {
        let limitations: Vec<&str> = self
            .lasting
            .iter()
            .chain(&self.clipboard_restore)
            .map(String::as_str)
            .collect();
        (!limitations.is_empty()).then(|| limitations.join("; "))
    }
}

/// A lease's cleanup result, held by callers waiting for that lease to end.
#[derive(Clone, Debug)]
pub struct CleanupOutcome(Arc<OnceLock<String>>);

impl CleanupOutcome {
    /// The unrestored state, if any, once the lease has ended.
    pub fn limitation(&self) -> Option<&str> {
        self.0.get().map(String::as_str)
    }
}

/// The controller's word that one desktop's backends may be restored: held
/// input released, virtual devices torn down, preserved state put back.
///
/// Restoring a desktop interrupts whoever is driving it, so it is done only
/// at the end of a lease and only under one of these, which the controller
/// hands out for a lease it has checked and is retaining as an exclusion:
/// until the grant is consumed — by [`Controller::end_lease`],
/// [`Controller::handover`] or [`Controller::abandon_session_cleanup`] — no
/// batch starts on the desktop and nobody else acquires it. A lease has at
/// most one grant at a time, and gets another only where a refused handover
/// abandoned the one before and kept the lease, so no restoration runs after
/// the lease it was granted for has ended. A caller holding no lease gets no grant and so has nothing
/// it may restore. The grant names its lease and is neither copied nor built
/// outside the controller.
#[derive(Debug)]
#[must_use = "a retained lease excludes every driver until the grant is consumed"]
pub struct SessionCleanup {
    desktop: DesktopId,
    session: DrivingSession,
    outcome: CleanupOutcome,
    unresolved: UnresolvedCleanup,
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

    /// Records this attempt and returns everything the lease's cleanup has
    /// left undone, this attempt's failures beside those of the attempts
    /// before it. A successful release of a replacement device cannot
    /// confirm a destroyed device's release. A restoration that can
    /// retry is reported from the latest attempt.
    pub fn record_attempt(&mut self, attempt: BackendCleanup) -> Option<String> {
        self.unresolved.add(attempt);
        self.unresolved.limitation()
    }

    fn publish_outcome(&self) {
        if let Some(limitation) = self.unresolved.limitation() {
            let _ = self.outcome.0.set(limitation);
        }
    }

    /// The driving session that is ending.
    pub const fn session(&self) -> DrivingSessionId {
        self.session.id
    }
}

/// One lease's ending, as a caller that asked to end it finds it.
#[derive(Debug)]
#[must_use = "an ending is complete only once its grant is consumed or awaited"]
pub enum LeaseEnding {
    /// The caller is the one ending the lease, and holds its only grant.
    Granted(SessionCleanup),
    /// Another ending of this lease is under way; the caller's own ending
    /// is complete once that one has ended the lease.
    Underway {
        desktop: DesktopId,
        session: DrivingSessionId,
        outcome: CleanupOutcome,
    },
}

impl LeaseEnding {
    pub const fn desktop(&self) -> DesktopId {
        match self {
            Self::Granted(cleanup) => cleanup.desktop,
            Self::Underway { desktop, .. } => *desktop,
        }
    }

    pub const fn session(&self) -> DrivingSessionId {
        match self {
            Self::Granted(cleanup) => cleanup.session.id,
            Self::Underway { session, .. } => *session,
        }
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
    /// The controller is shutting down and starts no new driving.
    ShuttingDown,
    /// This run of the controller has issued every desktop code, so it opens
    /// no further desktop until it restarts.
    DesktopCodesExhausted,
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
                write!(formatter, "unknown desktop {desktop}")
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
            Self::ShuttingDown => formatter.write_str("the controller is shutting down"),
            Self::DesktopCodesExhausted => formatter.write_str(
                "the controller has issued every desktop identifier; restart it to open another desktop",
            ),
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
    desktop_codes: DesktopCodes,
    connections: BTreeSet<ConnectionId>,
    live_desktop: DesktopId,
    desktops: BTreeMap<DesktopId, DesktopSlot>,
    observations: BTreeMap<ObservationId, RetainedObservation>,
    shutting_down: bool,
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
            desktop_codes: DesktopCodes::new(),
            connections: BTreeSet::new(),
            live_desktop: DesktopId::from_index(0).expect("there is a desktop code"),
            desktops: BTreeMap::new(),
            observations: BTreeMap::new(),
            shutting_down: false,
        };
        controller.live_desktop = controller
            .open_desktop(DesktopKind::Live, None)
            .expect("a new controller has issued no desktop code");
        controller
    }

    /// The operator's live desktop, served for as long as the controller runs.
    pub const fn live_desktop(&self) -> DesktopId {
        self.live_desktop
    }

    /// Opens the record and lease of a private desktop stood up for `owner`.
    pub fn open_private_desktop(&mut self, owner: ConnectionId) -> Result<DesktopId, LeaseError> {
        self.require_connection(owner)?;
        self.open_desktop(DesktopKind::Private, Some(owner))
            .ok_or(LeaseError::DesktopCodesExhausted)
    }

    /// The private desktop stood up for this connection, while it is open
    /// and not ending: the first opened, where it has several.
    pub fn private_desktop_of(&self, owner: ConnectionId) -> Option<DesktopId> {
        self.desktops
            .iter()
            .filter(|(_, slot)| {
                slot.kind == DesktopKind::Private && slot.owner == Some(owner) && !slot.closing
            })
            .min_by_key(|(_, slot)| slot.opened)
            .map(|(desktop, _)| *desktop)
    }

    /// Begins the end of a private desktop. From here the desktop takes no
    /// new lease, batch or observation, and its batch is cancelled; the
    /// ending of its lease, if it has one, is returned for the caller to
    /// complete before it closes the desktop. A desktop already ending is
    /// refused as unknown, since its end is another caller's.
    pub fn begin_desktop_end(
        &mut self,
        desktop: DesktopId,
    ) -> Result<Option<LeaseEnding>, LeaseError> {
        if desktop == self.live_desktop {
            return Err(LeaseError::LiveDesktop);
        }
        let slot = self
            .desktops
            .get_mut(&desktop)
            .filter(|slot| !slot.closing)
            .ok_or(LeaseError::UnknownDesktop(desktop))?;
        slot.closing = true;
        slot.cancel_active_execution();
        Ok(slot.begin_ending(desktop))
    }

    /// Forgets a private desktop: its lease ends, any batch on it is
    /// cancelled, and no observation of it grounds a later action. The
    /// caller ends the desktop's lease before calling this, as
    /// [`Controller::begin_desktop_end`] returns it.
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

    /// Reports whether the controller serves a desktop under this
    /// identifier, one whose end has not begun.
    pub fn serves_desktop(&self, desktop: DesktopId) -> bool {
        self.desktops
            .get(&desktop)
            .is_some_and(|slot| !slot.closing)
    }

    /// Every desktop the controller serves, in the order they were opened,
    /// with its owner and lease.
    pub fn desktop_states(&self) -> Vec<DesktopState> {
        let mut served: Vec<_> = self
            .desktops
            .iter()
            .filter(|(_, slot)| !slot.closing)
            .collect();
        served.sort_by_key(|(_, slot)| slot.opened);
        served
            .into_iter()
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

    /// Disconnects a client and releases its leases that have no ending
    /// in progress. An ending in progress keeps its lease until it finishes.
    pub fn disconnect(&mut self, connection: ConnectionId) -> Result<(), LeaseError> {
        if !self.connections.remove(&connection) {
            return Err(LeaseError::UnknownConnection(connection));
        }

        // A private desktop outlives its owner's connection; only the
        // leases the connection held end with it. A lease whose ending is
        // under way is left to that ending, which holds its only grant.
        for slot in self.desktops.values_mut() {
            if slot.driven_by(connection) && slot.ending_session().is_none() {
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
    /// desktop. An observation finished after its desktop's end began is
    /// refused, so nothing grounds an action on a desktop that has ended.
    pub fn record_observation(
        &mut self,
        owner: ConnectionId,
        desktop: DesktopId,
        grounding: ObservationGrounding,
    ) -> Result<ObservationId, LeaseError> {
        if !self.serves_desktop(desktop) {
            return Err(LeaseError::UnknownDesktop(desktop));
        }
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
        self.drop_pixels_beyond_the_newest(owner);
        Ok(id)
    }

    /// Drops the pixels of `owner`'s observations older than its
    /// [`OBSERVATIONS_WITH_PIXELS`] newest, and of every observation whose
    /// connection has gone, which nobody can name again.
    fn drop_pixels_beyond_the_newest(&mut self, owner: ConnectionId) {
        let mut kept = 0;
        for observation in self.observations.values_mut().rev() {
            if observation.grounding.application_pixels.is_none() {
                continue;
            }
            let keep = if observation.owner == owner {
                kept += 1;
                kept <= OBSERVATIONS_WITH_PIXELS
            } else {
                self.connections.contains(&observation.owner)
            };
            if !keep {
                observation.grounding.application_pixels = None;
            }
        }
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
        if self.shutting_down {
            return Err(LeaseError::ShuttingDown);
        }
        let slot = self.slot(desktop)?;
        if slot.ending.is_some() {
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
        if slot.ending.is_some() {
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

    /// Clears the in-flight marker after the batch has stopped touching backends
    /// and starts the idle interval for any retained lease that ran it.
    pub fn finish_execution(&mut self, connection: ConnectionId, now: Duration) {
        for slot in self.desktops.values_mut() {
            if slot.executing_for(connection) {
                slot.finish_execution(now);
            }
        }
    }

    pub fn execution_in_progress(&self, connection: ConnectionId) -> bool {
        self.desktops
            .values()
            .any(|slot| slot.executing_for(connection))
    }

    /// Reports whether a batch is in flight on this desktop.
    pub fn execution_on(&self, desktop: DesktopId) -> bool {
        self.desktops
            .get(&desktop)
            .is_some_and(|slot| slot.active_execution.is_some())
    }

    /// Reports whether a lease has ended: the desktop is gone, or is driven
    /// under another session or none.
    pub fn lease_ended(&self, desktop: DesktopId, session: DrivingSessionId) -> bool {
        self.desktops.get(&desktop).is_none_or(|slot| {
            slot.driving_session
                .is_none_or(|current| current.id != session)
        })
    }

    /// Picks up an ending that was found under way: `None` once the lease
    /// has ended, the ending still under way, or — when the ending was
    /// abandoned with the lease kept — a grant to end it now.
    pub fn continue_lease_ending(
        &mut self,
        desktop: DesktopId,
        session: DrivingSessionId,
    ) -> Option<LeaseEnding> {
        if self.lease_ended(desktop, session) {
            return None;
        }
        self.begin_lease_cleanup(desktop)
    }

    /// Cancels the owner's active batch on a desktop while retaining its
    /// lease for cleanup, and grants that cleanup. Refused for a connection
    /// that does not hold the desktop's lease, and while another ending of
    /// the lease is under way.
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
        match self.begin_lease_cleanup(desktop) {
            Some(LeaseEnding::Granted(cleanup)) => Ok(cleanup),
            Some(LeaseEnding::Underway { .. }) => Err(LeaseError::CleanupInProgress),
            None => Err(LeaseError::NoActiveLease),
        }
    }

    /// Starts the endings that Stop performs: one for each desktop the
    /// connection drives, with every batch of its own cancelled. A
    /// connection that drives nothing is granted nothing, so its Stop
    /// reaches no backend, whoever else is driving.
    pub fn begin_stop(&mut self, connection: ConnectionId) -> Result<Vec<LeaseEnding>, LeaseError> {
        self.require_connection(connection)?;
        Ok(self
            .desktops_driven_by(connection)
            .into_iter()
            .filter_map(|desktop| self.begin_lease_cleanup(desktop))
            .collect())
    }

    /// Starts the ending of whichever lease a desktop has, or names the
    /// ending already under way. `None` means the desktop has no driver,
    /// and so nothing held to release.
    pub fn begin_lease_cleanup(&mut self, desktop: DesktopId) -> Option<LeaseEnding> {
        self.desktops.get_mut(&desktop)?.begin_ending(desktop)
    }

    /// Ends the lease a grant was given for, consuming the grant. The caller
    /// has restored the desktop's backends under it.
    pub fn end_lease(&mut self, cleanup: SessionCleanup) {
        if let Some(slot) = self.desktops.get_mut(&cleanup.desktop)
            && slot.ending == Some(cleanup.session.id)
        {
            cleanup.publish_outcome();
            slot.release();
        }
    }

    /// Ends, like [`Controller::end_lease`], a lease that lapsed: it sat
    /// idle too long or its connection closed, so no reply carries what its
    /// cleanup left undone. The desktop keeps that for its next driver, who
    /// meets what was left behind; see [`Controller::take_lapse_report`].
    pub fn end_lapsed_lease(&mut self, cleanup: SessionCleanup) {
        if let Some(slot) = self.desktops.get_mut(&cleanup.desktop)
            && slot.ending == Some(cleanup.session.id)
            && let Some(limitation) = cleanup.unresolved.limitation()
        {
            slot.leave_report(limitation);
        }
        self.end_lease(cleanup);
    }

    /// Keeps, for a desktop's next driver, what the end of a lease left
    /// undone where the reply that was to say so reached nobody.
    pub fn leave_lapse_report(&mut self, desktop: DesktopId, limitation: String) {
        if let Some(slot) = self.desktops.get_mut(&desktop) {
            slot.leave_report(limitation);
        }
    }

    /// What lapsed leases on this desktop left undone, given out once.
    ///
    /// It is for the result of a batch, and not for a Query's: only a driver
    /// meets a key still held or a clipboard not put back, and a Query from
    /// a connection that never drives would use the report up.
    pub fn take_lapse_report(&mut self, desktop: DesktopId) -> Option<String> {
        let reports = std::mem::take(&mut self.desktops.get_mut(&desktop)?.left_by_lapse);
        (!reports.is_empty()).then(|| reports.join("; "))
    }

    /// Ends a session cleanup that will not be followed by the end of the
    /// lease, so the retained lease can execute again and idle expiry
    /// resumes. The lease keeps what the cleanup left undone, to report when
    /// it does end.
    pub fn abandon_session_cleanup(&mut self, cleanup: SessionCleanup) {
        if let Some(slot) = self.desktops.get_mut(&cleanup.desktop)
            && slot.ending == Some(cleanup.session.id)
        {
            slot.ending = None;
            slot.unresolved = cleanup.unresolved;
        }
    }

    /// Finishes a batch refused during grounding. Rolls back a provisional
    /// lease or restarts the idle interval of a retained lease. A lease
    /// whose ending has already begun stays with that ending.
    pub fn abort_execution(
        &mut self,
        connection: ConnectionId,
        release_lease: bool,
        now: Duration,
    ) {
        for slot in self.desktops.values_mut() {
            if slot.executing_for(connection) {
                slot.cancel_active_execution();
                slot.finish_execution(now);
                if release_lease && slot.driven_by(connection) && slot.ending.is_none() {
                    slot.release();
                }
            }
        }
    }

    /// Begins the controller's shutdown: every batch is cancelled, and no
    /// lease or batch starts from here on. Each lease is still ended by its
    /// own ending.
    pub fn begin_shutdown(&mut self) {
        self.shutting_down = true;
        for slot in self.desktops.values() {
            slot.cancel_active_execution();
        }
    }

    /// Revokes all session authority before the controller service terminates.
    pub fn terminate(&mut self) {
        for slot in self.desktops.values_mut() {
            slot.release();
        }
        self.connections.clear();
    }

    /// Records a request from the desktop's driver while its lease is
    /// current. A request cannot acquire a lease or revive an expired one.
    pub fn record_lease_request(
        &mut self,
        desktop: DesktopId,
        connection: ConnectionId,
        now: Duration,
    ) {
        if self.shutting_down || self.idle_lease_expired(desktop, now) {
            return;
        }
        if let Ok(slot) = self.slot_mut(desktop)
            && slot.ending.is_none()
            && let Some(session) = &mut slot.driving_session
            && session.owner == connection
        {
            session.last_activity = now;
        }
    }

    /// Reports expiry without releasing the lease which excludes cleanup races.
    pub fn idle_lease_expired(&self, desktop: DesktopId, now: Duration) -> bool {
        self.desktops.get(&desktop).is_some_and(|slot| {
            slot.active_execution.is_none()
                && slot.ending.is_none()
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
        match self.begin_lease_cleanup(desktop)? {
            LeaseEnding::Granted(cleanup) => Some(cleanup),
            LeaseEnding::Underway { .. } => {
                unreachable!("an expired lease has no ending under way")
            }
        }
    }

    /// Explicitly transfers a desktop's driving authority to another
    /// connected client, consuming the grant its old session's cleanup ran
    /// under.
    ///
    /// Handover starts a new session. The previous session identity must never
    /// authorise later actions, even when the target connected with the same
    /// logical client identity. A refused handover abandons the cleanup, and
    /// the old session keeps the lease and whatever its cleanup left undone.
    pub fn handover(
        &mut self,
        cleanup: SessionCleanup,
        target: ConnectionId,
        now: Duration,
    ) -> Result<DrivingSession, LeaseError> {
        // Validated again here because the target can disconnect while the
        // old session's backend cleanup runs.
        if let Err(error) = self.validate_handover(cleanup.desktop, cleanup.session.owner, target) {
            self.abandon_session_cleanup(cleanup);
            return Err(error);
        }

        let transferred = DrivingSession {
            id: DrivingSessionId::new(self.take_driving_session_sequence()),
            owner: target,
            last_activity: now,
        };
        let slot = self.slot_mut(cleanup.desktop)?;
        cleanup.publish_outcome();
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

    /// A desktop a request may still act on: served, and not ending.
    fn slot(&self, desktop: DesktopId) -> Result<&DesktopSlot, LeaseError> {
        self.desktops
            .get(&desktop)
            .filter(|slot| !slot.closing)
            .ok_or(LeaseError::UnknownDesktop(desktop))
    }

    fn slot_mut(&mut self, desktop: DesktopId) -> Result<&mut DesktopSlot, LeaseError> {
        self.desktops
            .get_mut(&desktop)
            .filter(|slot| !slot.closing)
            .ok_or(LeaseError::UnknownDesktop(desktop))
    }

    /// Opens a desktop under a code this run has not issued, or `None` once
    /// every code has been.
    fn open_desktop(
        &mut self,
        kind: DesktopKind,
        owner: Option<ConnectionId>,
    ) -> Option<DesktopId> {
        let opened = u64::from(self.desktop_codes.count);
        let desktop = self.desktop_codes.draw()?;
        self.desktops
            .insert(desktop, DesktopSlot::new(opened, kind, owner));
        Some(desktop)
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
    use std::{collections::BTreeSet, sync::Arc, time::Duration};

    use waldo_protocol::{ConnectionId, DesktopId, DesktopKind};

    use super::{
        BackendCleanup, Controller, DesktopCodes, DesktopSlot, FramePixels, LeaseEnding,
        LeaseError, MAX_RETAINED_OBSERVATIONS, OBSERVATIONS_WITH_PIXELS, ObservationGrounding,
        SessionCleanup,
    };

    const IDLE_TIMEOUT: Duration = Duration::from_secs(30);

    fn granted(ending: LeaseEnding) -> SessionCleanup {
        match ending {
            LeaseEnding::Granted(cleanup) => cleanup,
            LeaseEnding::Underway { .. } => panic!("the ending was already under way"),
        }
    }

    /// Ends every lease the connection drives, as Stop does once each
    /// desktop's backends are restored.
    fn stop(controller: &mut Controller, connection: ConnectionId) -> Result<(), LeaseError> {
        for ending in controller.begin_stop(connection)? {
            controller.end_lease(granted(ending));
        }
        Ok(())
    }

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
            accessibility_window: None,
            cursor_position: None,
            frame_fingerprint: 0,
            application_frame_fingerprint: 0,
            application_pixels: Some(FramePixels::new(Arc::from(output.as_bytes()))),
        }
    }

    #[test]
    fn a_draw_issues_the_code_it_lands_on_or_the_next_free_one() {
        let code = |index| DesktopId::from_index(index).unwrap();
        let last = DesktopId::CODES - 1;
        let mut codes = DesktopCodes::new();

        assert_eq!(codes.issue_from(7), Some(code(7)));
        assert_eq!(codes.issue_from(7), Some(code(8)));
        assert_eq!(codes.issue_from(7 + DesktopId::CODES), Some(code(9)));
        assert_eq!(codes.issue_from(last), Some(code(last)));
        assert_eq!(codes.issue_from(last), Some(code(0)));
    }

    #[test]
    fn desktop_codes_vary_between_controllers() {
        let sequence = || {
            let mut controller = Controller::new(IDLE_TIMEOUT);
            let owner = controller.connect();
            [
                controller.live_desktop(),
                controller.open_private_desktop(owner).unwrap(),
                controller.open_private_desktop(owner).unwrap(),
            ]
        };
        // Three matching draws are vanishingly unlikely across independent runs.
        assert_ne!(sequence(), sequence());
    }

    #[test]
    fn desktops_are_listed_in_opening_order_and_the_first_private_one_is_selected() {
        let mut controller = Controller::new(IDLE_TIMEOUT);
        let owner = controller.connect();
        let live = controller.live_desktop();
        // Install a fixture whose opening order disagrees with its code order.
        let later = (0..DesktopId::CODES)
            .map(|n| DesktopId::from_index(n).unwrap())
            .find(|id| *id != live)
            .unwrap();
        let first = (0..DesktopId::CODES)
            .map(|n| DesktopId::from_index(n).unwrap())
            .find(|id| *id != live && *id > later)
            .unwrap();
        controller.desktops.insert(
            first,
            DesktopSlot::new(1, DesktopKind::Private, Some(owner)),
        );
        controller.desktops.insert(
            later,
            DesktopSlot::new(2, DesktopKind::Private, Some(owner)),
        );
        let listed: Vec<_> = controller
            .desktop_states()
            .iter()
            .map(|state| state.id)
            .collect();
        assert_eq!(listed, [live, first, later]);
        assert_eq!(controller.private_desktop_of(owner), Some(first));
    }

    #[test]
    fn no_two_desktops_of_one_run_share_a_code() {
        let mut codes = DesktopCodes::new();
        let mut seen = BTreeSet::new();
        for _ in 0..DesktopId::CODES {
            assert!(seen.insert(codes.draw().unwrap()));
        }
        assert_eq!(codes.draw(), None);
        assert_eq!(codes.issue_from(0), None);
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
        controller.end_lease(cleanup);
        assert_eq!(controller.driving_session(live), None);
    }

    #[test]
    fn a_long_batch_gets_the_full_idle_timeout_after_finishing() {
        let mut controller = Controller::new(IDLE_TIMEOUT);
        let live = controller.live_desktop();
        let owner = controller.connect();
        let authority = controller
            .begin_execution(live, owner, Duration::ZERO)
            .unwrap();

        let finished_at = IDLE_TIMEOUT * 2;
        assert!(controller.begin_idle_cleanup(finished_at).is_none());
        let private = controller.open_private_desktop(owner).unwrap();
        let untouched = controller
            .acquire_driving_lease(private, owner, finished_at - IDLE_TIMEOUT)
            .unwrap();
        controller.finish_execution(owner, finished_at);
        let expired = controller.begin_idle_cleanup(finished_at).unwrap();
        assert_eq!(expired.session(), untouched.id());
        controller.end_lease(expired);
        assert!(controller.begin_idle_cleanup(finished_at).is_none());
        assert!(
            controller
                .begin_idle_cleanup(finished_at + IDLE_TIMEOUT - Duration::from_millis(1))
                .is_none()
        );
        let cleanup = controller
            .begin_idle_cleanup(finished_at + IDLE_TIMEOUT)
            .unwrap();
        assert_eq!(cleanup.session(), authority.session().id());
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

        assert!(controller.begin_stop(observer).unwrap().is_empty());
        assert_eq!(
            controller
                .begin_session_cleanup(live, observer)
                .unwrap_err(),
            LeaseError::NotOwner { owner: mcp }
        );
        assert_eq!(controller.driving_session(live).unwrap().owner(), mcp);
        assert!(stop(&mut controller, mcp).is_ok());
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

        let mut cleanup = controller.begin_session_cleanup(live, mcp).unwrap();
        cleanup.record_attempt(BackendCleanup {
            keyboard: Some("input held".into()),
            ..BackendCleanup::default()
        });
        let mut stopping = controller.begin_stop(mcp).unwrap();
        let LeaseEnding::Underway { outcome, .. } = stopping.pop().unwrap() else {
            panic!("Stop should wait for handover");
        };
        let handed_at = Duration::from_secs(5);
        let transferred = controller.handover(cleanup, cli, handed_at).unwrap();

        assert_eq!(outcome.limitation(), Some("input held"));
        assert_ne!(transferred.id(), original.id());
        assert_eq!(transferred.owner(), cli);
        assert_eq!(controller.driving_session(live), Some(transferred));
        assert!(
            controller
                .begin_idle_cleanup(handed_at + IDLE_TIMEOUT - Duration::from_nanos(1))
                .is_none()
        );
        let expired = controller
            .begin_idle_cleanup(handed_at + IDLE_TIMEOUT)
            .unwrap();
        assert_eq!(expired.session(), transferred.id());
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

        stop(&mut controller, owner).unwrap();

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

        let cleanup = controller.begin_session_cleanup(live, owner).unwrap();

        assert!(authority.cancellation().is_cancelled());
        assert!(matches!(
            controller.begin_execution(live, competitor, Duration::from_secs(1)),
            Err(LeaseError::ExecutionInProgress | LeaseError::HeldBy(_))
        ));
        controller.finish_execution(owner, Duration::from_secs(1));
        assert!(matches!(
            controller.begin_execution(live, competitor, Duration::from_secs(1)),
            Err(LeaseError::CleanupInProgress)
        ));
        assert!(matches!(
            controller.begin_execution(live, owner, Duration::from_secs(1)),
            Err(LeaseError::CleanupInProgress)
        ));
        controller.end_lease(cleanup);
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
        assert_eq!(granted.len(), 2);
        assert_eq!(
            granted
                .iter()
                .map(|ending| (ending.desktop(), matches!(ending, LeaseEnding::Granted(_))))
                .collect::<BTreeSet<_>>(),
            BTreeSet::from([(live, true), (private, true)])
        );
        let live_ending = granted.iter().find(|ending| ending.desktop() == live);
        assert_eq!(live_ending.unwrap().session(), session.id());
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
        controller.end_lease(cleanup);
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
        let cleanup = controller.begin_session_cleanup(live, owner).unwrap();

        assert!(matches!(
            controller.begin_execution(live, owner, Duration::from_secs(1)),
            Err(LeaseError::CleanupInProgress)
        ));
        assert!(matches!(
            controller.begin_execution(live, target, Duration::from_secs(1)),
            Err(LeaseError::CleanupInProgress)
        ));

        controller
            .handover(cleanup, target, Duration::from_secs(1))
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
        let cleanup = controller.begin_session_cleanup(live, owner).unwrap();
        assert!(!controller.idle_lease_expired(live, IDLE_TIMEOUT));
        assert!(matches!(
            controller.begin_execution(live, other, Duration::ZERO),
            Err(LeaseError::CleanupInProgress)
        ));

        controller.abandon_session_cleanup(cleanup);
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
        stop(&mut controller, owner).unwrap();

        assert!(matches!(
            controller.begin_execution(live, next, Duration::from_secs(1)),
            Err(LeaseError::ExecutionInProgress)
        ));

        controller.finish_execution(owner, Duration::from_secs(1));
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

        controller.abort_execution(owner, authority.acquired_lease(), Duration::ZERO);
        assert_eq!(controller.driving_session(live), None);

        let private = controller.open_private_desktop(owner).unwrap();
        controller
            .acquire_driving_lease(private, owner, Duration::ZERO)
            .unwrap();
        controller
            .acquire_driving_lease(live, owner, Duration::from_secs(1))
            .unwrap();
        let authority = controller
            .begin_execution(live, owner, Duration::from_secs(2))
            .unwrap();
        assert!(!authority.acquired_lease());
        let aborted_at = Duration::from_secs(3);
        controller.abort_execution(owner, authority.acquired_lease(), aborted_at);
        assert_eq!(controller.driving_session(live).unwrap().owner(), owner);
        assert!(
            !controller
                .idle_lease_expired(live, aborted_at + IDLE_TIMEOUT - Duration::from_millis(1))
        );
        assert!(controller.idle_lease_expired(live, aborted_at + IDLE_TIMEOUT));
        assert!(controller.idle_lease_expired(private, IDLE_TIMEOUT));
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
            controller.begin_stop(missing).unwrap_err(),
            LeaseError::UnknownConnection(missing)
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
            controller.validate_handover(live, mcp, cli),
            Err(LeaseError::NoActiveLease)
        );
        let session = controller
            .acquire_driving_lease(live, mcp, Duration::ZERO)
            .unwrap();
        assert_eq!(
            controller.validate_handover(live, cli, mcp),
            Err(LeaseError::NotOwner { owner: mcp })
        );
        let cleanup = controller.begin_session_cleanup(live, mcp).unwrap();
        assert_eq!(
            controller.handover(cleanup, missing, Duration::ZERO),
            Err(LeaseError::UnknownConnection(missing))
        );
        // The refused handover abandoned its cleanup: the old session keeps
        // the lease and can drive again.
        assert_eq!(controller.driving_session(live), Some(session));
        assert!(
            controller
                .begin_execution(live, mcp, Duration::ZERO)
                .is_ok()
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
        stop(&mut controller, second).unwrap();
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
        let observed = controller
            .record_observation(owner, private, grounding("PRIVATE-1"))
            .unwrap();
        let kept = controller
            .record_observation(owner, live, grounding("DP-1"))
            .unwrap();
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
    fn a_stop_overlapping_a_batch_refused_in_validation_leaves_the_desktop_drivable() {
        let mut controller = Controller::new(IDLE_TIMEOUT);
        let live = controller.live_desktop();
        let driver = controller.connect();
        let next = controller.connect();
        let authority = controller
            .begin_execution(live, driver, Duration::ZERO)
            .unwrap();
        assert!(authority.acquired_lease());

        // Stop begins while the batch is still validating its grounding,
        // and the validation then fails and rolls back what it acquired.
        let ending = granted(controller.begin_stop(driver).unwrap().remove(0));
        controller.abort_execution(driver, authority.acquired_lease(), Duration::ZERO);

        // The lease is the ending's to end, not the rollback's.
        assert_eq!(controller.driving_session(live), Some(authority.session()));
        controller.end_lease(ending);
        assert_eq!(controller.driving_session(live), None);
        assert!(
            controller
                .begin_execution(live, next, Duration::ZERO)
                .is_ok()
        );
    }

    #[test]
    fn a_lease_has_one_ending_and_any_other_waits_for_it() {
        let mut controller = Controller::new(IDLE_TIMEOUT);
        let live = controller.live_desktop();
        let driver = controller.connect();
        let later = controller.connect();
        let session = controller
            .acquire_driving_lease(live, driver, Duration::ZERO)
            .unwrap();
        let idle = controller.begin_idle_cleanup(IDLE_TIMEOUT).unwrap();

        // Stop, a disconnect, a handover and the controller's own endings
        // meeting the idle ending are given no second grant.
        let stopping = controller.begin_stop(driver).unwrap();
        assert!(matches!(
            stopping.as_slice(),
            [LeaseEnding::Underway { desktop, session: ending, .. }]
                if *desktop == live && *ending == session.id()
        ));
        assert!(matches!(
            controller.begin_lease_cleanup(live),
            Some(LeaseEnding::Underway { .. })
        ));
        assert_eq!(
            controller.begin_session_cleanup(live, driver).unwrap_err(),
            LeaseError::CleanupInProgress
        );
        controller.disconnect(driver).unwrap();
        assert_eq!(controller.driving_session(live), Some(session));
        assert!(!controller.lease_ended(live, session.id()));

        controller.end_lease(idle);
        assert!(controller.lease_ended(live, session.id()));

        // A later driver's lease is no part of the ending that was waited
        // on: nothing is granted against it on the old lease's account.
        let replacement = controller
            .acquire_driving_lease(live, later, Duration::ZERO)
            .unwrap();
        assert!(
            controller
                .continue_lease_ending(live, session.id())
                .is_none()
        );
        assert_eq!(controller.driving_session(live), Some(replacement));
    }

    #[test]
    fn the_end_of_a_desktop_refuses_a_batch_that_resolved_it_earlier() {
        let mut controller = Controller::new(IDLE_TIMEOUT);
        let owner = controller.connect();
        let private = controller.open_private_desktop(owner).unwrap();

        // An Act that resolved the desktop before its end began reaches the
        // controller only afterwards.
        assert!(controller.begin_desktop_end(private).unwrap().is_none());
        assert_eq!(
            controller
                .begin_execution(private, owner, Duration::ZERO)
                .unwrap_err(),
            LeaseError::UnknownDesktop(private)
        );
        assert_eq!(
            controller.acquire_driving_lease(private, owner, Duration::ZERO),
            Err(LeaseError::UnknownDesktop(private))
        );
        assert_eq!(controller.private_desktop_of(owner), None);
        assert!(!controller.serves_desktop(private));
        assert!(
            !controller
                .desktop_states()
                .iter()
                .any(|state| state.id == private)
        );
        assert_eq!(
            controller.begin_desktop_end(private).unwrap_err(),
            LeaseError::UnknownDesktop(private)
        );
        controller.close_private_desktop(private).unwrap();
        let live = controller.live_desktop();
        assert_eq!(
            controller.begin_desktop_end(live).unwrap_err(),
            LeaseError::LiveDesktop
        );
    }

    #[test]
    fn the_end_of_a_driven_desktop_ends_its_lease_first() {
        let mut controller = Controller::new(IDLE_TIMEOUT);
        let owner = controller.connect();
        let target = controller.connect();
        let private = controller.open_private_desktop(owner).unwrap();
        let authority = controller
            .begin_execution(private, owner, Duration::ZERO)
            .unwrap();

        let ending = granted(controller.begin_desktop_end(private).unwrap().unwrap());
        assert!(authority.cancellation().is_cancelled());
        assert_eq!(ending.session(), authority.session().id());
        controller.finish_execution(owner, Duration::from_secs(1));
        controller.end_lease(ending);
        assert!(controller.lease_ended(private, authority.session().id()));
        controller.close_private_desktop(private).unwrap();

        // A handover whose cleanup was under way when the desktop's end
        // began is refused, and the end takes the lease over.
        let other = controller.open_private_desktop(owner).unwrap();
        let session = controller
            .acquire_driving_lease(other, owner, Duration::ZERO)
            .unwrap();
        let mut handover = controller.begin_session_cleanup(other, owner).unwrap();
        handover.record_attempt(BackendCleanup {
            keyboard: Some("input held".into()),
            clipboard: Some("temporary paste could not be restored".into()),
            clipboard_restore: Some("clipboard not restored".into()),
            ..BackendCleanup::default()
        });
        let LeaseEnding::Underway { outcome, .. } =
            controller.begin_desktop_end(other).unwrap().unwrap()
        else {
            panic!("the desktop ending should wait for handover");
        };
        assert_eq!(
            controller.handover(handover, target, Duration::ZERO),
            Err(LeaseError::UnknownDesktop(other))
        );
        let mut taken_over = granted(
            controller
                .continue_lease_ending(other, session.id())
                .unwrap(),
        );
        assert!(outcome.limitation().is_none());
        assert_eq!(
            taken_over
                .record_attempt(BackendCleanup::default())
                .as_deref(),
            Some("input held; temporary paste could not be restored")
        );
        controller.end_lease(taken_over);
        assert!(controller.lease_ended(other, session.id()));
        assert_eq!(
            outcome.limitation(),
            Some("input held; temporary paste could not be restored")
        );
    }

    /// Two pastes of one lease can each fail to give back what they found,
    /// one before a refused handover and one after. The report of the second
    /// is as much the agent's to hear as that of the first.
    #[test]
    fn a_retained_lease_reports_each_failure_of_the_same_backend() {
        let mut controller = Controller::new(IDLE_TIMEOUT);
        let live = controller.live_desktop();
        let owner = controller.connect();
        controller
            .acquire_driving_lease(live, owner, Duration::ZERO)
            .unwrap();
        let failed = |clipboard: &str, clipboard_restore: Option<&str>| BackendCleanup {
            keyboard: Some("keys may still be held".into()),
            clipboard: Some(clipboard.into()),
            clipboard_restore: clipboard_restore.map(str::to_owned),
            ..BackendCleanup::default()
        };

        let mut refused = controller.begin_session_cleanup(live, owner).unwrap();
        assert_eq!(
            refused
                .record_attempt(failed("first paste", Some("guard, first try")))
                .as_deref(),
            Some("keys may still be held; first paste; guard, first try")
        );
        controller.abandon_session_cleanup(refused);

        let mut ending = controller.begin_session_cleanup(live, owner).unwrap();
        let LeaseEnding::Underway { outcome, .. } = controller.begin_lease_cleanup(live).unwrap()
        else {
            panic!("a second ending waits for the first");
        };
        let whole = "keys may still be held; first paste; second paste; guard, second try";
        assert_eq!(
            ending
                .record_attempt(failed("second paste", Some("guard, second try")))
                .as_deref(),
            Some(whole)
        );
        controller.end_lease(ending);
        assert_eq!(outcome.limitation(), Some(whole));

        // The next lease answers for its own cleanup alone.
        controller
            .acquire_driving_lease(live, owner, Duration::ZERO)
            .unwrap();
        let mut next = controller.begin_session_cleanup(live, owner).unwrap();
        assert_eq!(next.record_attempt(BackendCleanup::default()), None);
        controller.end_lease(next);
    }

    #[test]
    fn what_a_lapsed_lease_left_is_told_once_and_on_its_own_desktop() {
        let mut controller = Controller::new(IDLE_TIMEOUT);
        let live = controller.live_desktop();
        let owner = controller.connect();
        let private = controller.open_private_desktop(owner).unwrap();
        let end = |controller: &mut Controller, left: Option<&str>, lapsed: bool| {
            controller
                .acquire_driving_lease(live, owner, Duration::ZERO)
                .unwrap();
            let mut cleanup = controller.begin_session_cleanup(live, owner).unwrap();
            cleanup.record_attempt(BackendCleanup {
                other: left.map(str::to_owned),
                ..BackendCleanup::default()
            });
            if lapsed {
                controller.end_lapsed_lease(cleanup);
            } else {
                controller.end_lease(cleanup);
            }
        };

        // A lease whose ending somebody was told of leaves nothing to tell.
        end(&mut controller, Some("told in a reply"), false);
        assert_eq!(controller.take_lapse_report(live), None);

        // Reports wait for a driver through leases that end before one of
        // their batches answers, and the same words are kept once.
        end(&mut controller, Some("a key may be held"), true);
        end(&mut controller, Some("a key may be held"), true);
        end(&mut controller, Some("the clipboard was lost"), true);
        end(&mut controller, None, true);
        assert_eq!(controller.take_lapse_report(private), None);
        assert_eq!(
            controller.take_lapse_report(live).as_deref(),
            Some("a key may be held; the clipboard was lost")
        );
        assert_eq!(controller.take_lapse_report(live), None);
    }

    #[test]
    fn an_observation_finished_after_its_desktop_ended_is_not_recorded() {
        let mut controller = Controller::new(IDLE_TIMEOUT);
        let owner = controller.connect();
        let private = controller.open_private_desktop(owner).unwrap();

        assert!(controller.begin_desktop_end(private).unwrap().is_none());
        assert_eq!(
            controller.record_observation(owner, private, grounding("PRIVATE-1")),
            Err(LeaseError::UnknownDesktop(private))
        );
        controller.close_private_desktop(private).unwrap();
        assert_eq!(
            controller.record_observation(owner, private, grounding("PRIVATE-1")),
            Err(LeaseError::UnknownDesktop(private))
        );
        assert!(controller.observations.is_empty());
    }

    #[test]
    fn shutdown_cancels_every_batch_and_starts_no_driving() {
        let mut controller = Controller::new(IDLE_TIMEOUT);
        let live = controller.live_desktop();
        let driver = controller.connect();
        let latecomer = controller.connect();
        let private = controller.open_private_desktop(latecomer).unwrap();
        let authority = controller
            .begin_execution(live, driver, Duration::ZERO)
            .unwrap();

        controller.begin_shutdown();

        assert!(authority.cancellation().is_cancelled());
        assert_eq!(
            controller.acquire_driving_lease(private, latecomer, Duration::ZERO),
            Err(LeaseError::ShuttingDown)
        );
        // Each lease is still ended by its own ending.
        assert_eq!(controller.driving_session(live), Some(authority.session()));
        assert!(matches!(
            controller.begin_stop(driver).unwrap().as_slice(),
            [LeaseEnding::Granted(_)]
        ));
    }

    #[test]
    fn observation_identifiers_are_unique_within_the_controller_session() {
        let mut controller = Controller::new(IDLE_TIMEOUT);
        let live = controller.live_desktop();
        let owner = controller.connect();

        let first = controller
            .record_observation(owner, live, grounding("DP-1"))
            .unwrap();
        let second = controller
            .record_observation(owner, live, grounding("DP-2"))
            .unwrap();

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
        let id = controller
            .record_observation(observer, live, grounding("DP-1"))
            .unwrap();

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
        let oldest = controller
            .record_observation(owner, live, grounding("oldest"))
            .unwrap();
        for sequence in 1..=MAX_RETAINED_OBSERVATIONS {
            controller
                .record_observation(owner, live, grounding(&format!("output-{sequence}")))
                .unwrap();
        }

        assert_eq!(controller.observation(owner, oldest), None);
        assert_eq!(controller.observations.len(), MAX_RETAINED_OBSERVATIONS);
    }

    #[test]
    fn only_the_newest_observations_keep_their_pixels() {
        let mut controller = Controller::new(IDLE_TIMEOUT);
        let live = controller.live_desktop();
        let owner = controller.connect();
        let observations: Vec<_> = (0..=OBSERVATIONS_WITH_PIXELS)
            .map(|sequence| {
                controller
                    .record_observation(owner, live, grounding(&format!("output-{sequence}")))
                    .unwrap()
            })
            .collect();
        let pixels = |id| {
            controller
                .observation(owner, id)
                .unwrap()
                .application_pixels
                .clone()
        };

        assert_eq!(pixels(observations[0]), None);
        assert_eq!(
            pixels(observations[1]),
            Some(FramePixels::new(Arc::from("output-1".as_bytes())))
        );
        assert!(observations[1..].iter().all(|id| pixels(*id).is_some()));
    }

    #[test]
    fn each_connection_keeps_the_pixels_of_its_own_newest_observations() {
        let mut controller = Controller::new(IDLE_TIMEOUT);
        let live = controller.live_desktop();
        let (first, second) = (controller.connect(), controller.connect());
        let private = controller.open_private_desktop(second).unwrap();
        let kept = controller
            .record_observation(first, live, grounding("first"))
            .unwrap();
        for sequence in 0..OBSERVATIONS_WITH_PIXELS * 2 {
            controller
                .record_observation(second, private, grounding(&format!("second-{sequence}")))
                .unwrap();
        }

        assert!(
            controller
                .observation(first, kept)
                .unwrap()
                .application_pixels
                .is_some()
        );
    }

    #[test]
    fn a_gone_connections_observations_lose_their_pixels() {
        let mut controller = Controller::new(IDLE_TIMEOUT);
        let live = controller.live_desktop();
        let (gone, staying) = (controller.connect(), controller.connect());
        let id = controller
            .record_observation(gone, live, grounding("gone"))
            .unwrap();
        controller.disconnect(gone).unwrap();
        controller
            .record_observation(staying, live, grounding("staying"))
            .unwrap();

        assert_eq!(
            controller.observations[&id].grounding.application_pixels,
            None
        );
    }
}
