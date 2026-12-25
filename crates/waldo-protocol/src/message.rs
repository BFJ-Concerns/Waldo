use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{
    Action, Capabilities, ClientId, CompatibilityProfile, ConnectionId, DesktopId, DesktopSelector,
    DesktopState, DrivingSessionId, LaunchEnvironment, Observation, ObservationId, OutputState,
    Predicate, ProtocolError, RequestId, SourceSelector, WindowId, WindowState, WorkspaceState,
};

/// Parameters for a fresh or continued visual observation.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ObserveRequest {
    pub source: SourceSelector,
    pub continue_from: Option<ObservationId>,
    pub include_accessibility: bool,
    /// The window whose elements to read in place of the focused window's, by
    /// its `id` from a Query with `include_windows` true. It has to be on the
    /// workspace the observed output shows, and needs no focus. Nor do the
    /// accessibility operations `invoke`, `set_text`, `set_value` and
    /// `select` on its elements, in a batch citing this observation. The
    /// operation `focus`, keys, text, pastes and pointer input still need the
    /// window focused. Waldo cannot tell whether a tiled window is scrolled
    /// out of view or covered, so act on an element only where the image
    /// shows it in plain sight. Refused as `invalid_request` unless
    /// `include_accessibility` is true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accessibility_window: Option<WindowId>,
    /// The desktop to observe. A request naming none observes the caller's
    /// own private desktop, standing it up as `private` would.
    pub desktop: Option<DesktopSelector>,
}

impl ObserveRequest {
    /// A fresh observation of `source` with every other option unset, for a
    /// caller to set those it uses by struct update. A field added here is
    /// then met only by the code that uses it.
    pub const fn new(source: SourceSelector, desktop: Option<DesktopSelector>) -> Self {
        Self {
            source,
            continue_from: None,
            include_accessibility: false,
            accessibility_window: None,
            desktop,
        }
    }
}

/// One ordered, observation-grounded action batch.
///
/// It runs on the desktop its cited observation was taken on, and names no
/// desktop of its own.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ActRequest {
    pub observation_id: ObservationId,
    pub actions: Vec<Action>,
    pub verification: Vec<Predicate>,
}

impl ActRequest {
    /// A batch that verifies nothing, its other options unset as in
    /// [`ObserveRequest::new`].
    pub const fn new(observation_id: ObservationId, actions: Vec<Action>) -> Self {
        Self {
            observation_id,
            actions,
            verification: Vec::new(),
        }
    }
}

/// Selects optional detail for a read-only desktop-state query.
#[derive(Clone, Debug, Default, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct QueryRequest {
    pub include_windows: bool,
    /// The desktop whose outputs, windows, focus and lease to report. A
    /// request naming none reports the caller's own private desktop,
    /// standing it up as `private` would. The list of desktops is reported
    /// either way.
    pub desktop: Option<DesktopSelector>,
}

impl QueryRequest {
    /// A query of `desktop` that lists no windows, its other options unset as
    /// in [`ObserveRequest::new`].
    pub const fn new(desktop: Option<DesktopSelector>) -> Self {
        Self {
            include_windows: false,
            desktop,
        }
    }
}

/// Requests cancellation and lease release for the caller's driving session
/// on every desktop it drives.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StopRequest {}

/// Explicitly transfers the driving lease to another connected client.
#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HandoverRequest {
    pub target: ConnectionId,
    /// The desktop whose lease to transfer. A request naming none transfers
    /// the one lease the caller holds, and is refused when it holds several.
    pub desktop: Option<DesktopSelector>,
}

impl HandoverRequest {
    /// A transfer of the one lease the caller holds, its other options unset
    /// as in [`ObserveRequest::new`].
    pub const fn new(target: ConnectionId) -> Self {
        Self {
            target,
            desktop: None,
        }
    }
}

/// Ends one private desktop, with every application launched in it.
#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EndDesktopRequest {
    pub desktop_id: DesktopId,
}

/// Asks for the environment that places a program on one private desktop.
///
/// The sender is the process about to become that program: it applies the
/// environment to itself and executes the program in its own place, so the
/// shell that started it holds the program's process identity.
#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PrepareLaunchRequest {
    pub desktop_id: DesktopId,
}

/// Messages accepted by the private controller socket.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ClientMessage {
    Hello {
        request_id: RequestId,
        schema_major: u16,
        /// Reserved for wire compatibility; unread by the controller.
        client_id: ClientId,
    },
    Observe {
        request_id: RequestId,
        request: ObserveRequest,
    },
    Act {
        request_id: RequestId,
        request: ActRequest,
    },
    Query {
        request_id: RequestId,
        request: QueryRequest,
    },
    Stop {
        request_id: RequestId,
        request: StopRequest,
    },
    Handover {
        request_id: RequestId,
        request: HandoverRequest,
    },
    ListDesktops {
        request_id: RequestId,
    },
    /// Stands up a new private desktop for the caller, whatever private
    /// desktops it already has.
    StartDesktop {
        request_id: RequestId,
    },
    EndDesktop {
        request_id: RequestId,
        request: EndDesktopRequest,
    },
    PrepareLaunch {
        request_id: RequestId,
        request: PrepareLaunchRequest,
    },
}

impl ClientMessage {
    /// Correlates a response without depending on the operation variant.
    pub const fn request_id(&self) -> RequestId {
        match self {
            Self::Hello { request_id, .. }
            | Self::Observe { request_id, .. }
            | Self::Act { request_id, .. }
            | Self::Query { request_id, .. }
            | Self::Stop { request_id, .. }
            | Self::Handover { request_id, .. }
            | Self::ListDesktops { request_id }
            | Self::StartDesktop { request_id }
            | Self::EndDesktop { request_id, .. }
            | Self::PrepareLaunch { request_id, .. } => *request_id,
        }
    }
}

/// The backend route actually used for one action.
#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionRoute {
    VirtualPointer,
    VirtualKeyboard,
    Accessibility,
    Clipboard,
    ClipboardPaste,
    NiriIpc,
    Screencopy,
    ControllerWait,
}

/// The disposition of one ordered action.
#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReceiptStatus {
    Executed,
    Failed,
    /// The backend may have acted, but its authoritative acknowledgement was lost.
    Indeterminate,
    NotExecuted,
}

/// Non-structural data returned by an action which produces a value.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ActionOutput {
    Clipboard {
        /// The type the clipboard offered the data under: the one the read
        /// asked for, or the `charset=utf-8` form of a `text/*` type asked
        /// for without a parameter.
        mime_type: String,
        data_base64: String,
        /// Decoded contents of a supported text representation.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
    },
    ClipboardPreservation {
        preservation_id: crate::ClipboardPreservationId,
    },
}

/// Why an action batch stopped before nominal completion.
#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    Completed,
    ExecutionFailed,
    TargetLost,
    StaleObservation,
    GeometryChanged,
    FocusChanged,
    WaitFailed,
    VerificationFailed,
    Cancelled,
}

/// Whether the intended application state was established independently of dispatch.
#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ApplicationOutcome {
    Completed,
    Failed,
    Inconclusive,
}

/// What bounded post-action sampling saw of the application's pixels. Each
/// state is a claim about the frames compared, and
/// [`CompletionEvidence::frames_compared`] says how many those were.
#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ApplicationFrameState {
    /// No compared frame differed from the one before it. That holds of no
    /// comparisons as it does of many, so beside a `frames_compared` of zero
    /// it says nothing of the screen.
    Unchanged,
    CursorOnly,
    Settled,
    Changing,
}

/// Relationship between the requested verification predicates.
#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceAgreement {
    NotEvaluated,
    Agreed,
    Contradictory,
}

/// Bounded evidence returned separately from ordered dispatch receipts.
#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
pub struct CompletionEvidence {
    pub frame_state: ApplicationFrameState,
    /// How many frames post-action sampling compared with the frame before:
    /// the first with the cited observation's where the result shows that
    /// observation's source, and each later one with the sample before it.
    /// Zero means no two frames were compared, and `frame_state` is then
    /// `unchanged` for want of evidence. Absent where the controller that
    /// wrote the result reports no count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frames_compared: Option<u32>,
    pub settle_deadline_reached: bool,
    pub verification_agreement: EvidenceAgreement,
}

/// Structural evidence for one action, excluding sensitive payloads.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
pub struct ActionReceipt {
    pub index: usize,
    pub status: ReceiptStatus,
    pub route: Option<ActionRoute>,
    pub error: Option<ProtocolError>,
    /// Mechanical outcome for a wait action; absent for other action kinds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub predicate_result: Option<bool>,
    /// Value produced by this action, absent for actions which only mutate state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<ActionOutput>,
}

/// Result of an ordered action batch and bounded post-action sampling.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
pub struct ActResult {
    pub driving_session: DrivingSessionId,
    pub receipts: Vec<ActionReceipt>,
    /// First action known not to have run; skips an earlier indeterminate dispatch.
    pub first_not_executed: Option<usize>,
    pub stop_reason: StopReason,
    /// Fresh post-action observation from bounded sampling, absent when capture failed.
    /// Consult `completion_evidence` to determine whether the application settled.
    #[serde(default)]
    pub observation: Option<Observation>,
    /// Failure after ordered execution which could not be attached to one action receipt,
    /// or the end of the private desktop the batch ran on, which cut it short.
    #[serde(default)]
    pub completion_error: Option<ProtocolError>,
    pub verification: Vec<bool>,
    /// Application-state conclusion; never inferred from an executed receipt alone.
    pub application_outcome: ApplicationOutcome,
    pub completion_evidence: CompletionEvidence,
    /// What an earlier driving lease on this desktop left unrestored when it
    /// lapsed or its client had gone, with no reply to say so. It is no
    /// failure of this batch. Told once, in the first result after it;
    /// absent when there is nothing to tell.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_lease_limitation: Option<String>,
}

/// Read-only controller and desktop state.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
pub struct QueryResult {
    /// The desktop the outputs, workspaces, windows, focus, keyboard layout
    /// and lease below describe.
    pub desktop_id: DesktopId,
    /// Every desktop the controller serves, the live one included.
    pub desktops: Vec<DesktopState>,
    pub capabilities: Capabilities,
    pub profile: CompatibilityProfile,
    pub outputs: Vec<OutputState>,
    pub workspaces: Vec<WorkspaceState>,
    pub windows: Vec<WindowState>,
    pub focused_window: Option<crate::WindowId>,
    pub keyboard_layouts: Vec<String>,
    pub active_keyboard_layout: Option<String>,
    pub driving_session: Option<DrivingSessionId>,
    pub driving_connection: Option<ConnectionId>,
}

/// One driving session a Stop ended, and the desktop it drove.
#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
pub struct ReleasedSession {
    pub desktop_id: DesktopId,
    pub driving_session: DrivingSessionId,
}

/// Result of stopping the caller's driving sessions.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
pub struct StopResult {
    /// Every driving session the Stop ended, one for each desktop the
    /// caller drove; empty when it drove none.
    pub released_sessions: Vec<ReleasedSession>,
    /// Payload-free reason session cleanup left desktop state unrestored,
    /// such as the operator's clipboard; absent when cleanup completed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cleanup_limitation: Option<String>,
}

/// Result of an explicit lease handover.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
pub struct HandoverResult {
    pub previous_session: DrivingSessionId,
    pub driving_session: DrivingSessionId,
    pub owner: ConnectionId,
    /// Payload-free reason the previous session's cleanup left desktop
    /// state unrestored; absent when cleanup completed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cleanup_limitation: Option<String>,
}

/// Result of standing up a private desktop.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
pub struct StartDesktopResult {
    pub desktop_id: DesktopId,
}

/// Result of ending a private desktop.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
pub struct EndDesktopResult {
    pub desktop_id: DesktopId,
    /// Payload-free reason something was left behind: desktop state the
    /// clean-up of the desktop's driving lease could not restore, processes
    /// of the desktop that could not all be ended, or its runtime directory,
    /// which could not be removed. Absent when this end met none of those.
    /// Where a Stop was already cleaning up the lease, what that left is in
    /// the Stop's own result and not here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cleanup_limitation: Option<String>,
}

/// Messages returned by the private controller socket.
///
/// Result structures intentionally accept unknown fields so an older binding
/// can ignore additive data from a newer controller within this major version.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMessage {
    Connected {
        request_id: RequestId,
        connection_id: ConnectionId,
        capabilities: Capabilities,
        /// The live desktop's identifier, so that a binding knows a request
        /// naming it as `existing` for one about the live desktop. Absent
        /// where the controller that wrote the reply does not report it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        live_desktop: Option<DesktopId>,
    },
    Observed {
        request_id: RequestId,
        observation: Observation,
    },
    Acted {
        request_id: RequestId,
        result: ActResult,
    },
    Queried {
        request_id: RequestId,
        result: Box<QueryResult>,
    },
    Stopped {
        request_id: RequestId,
        result: StopResult,
    },
    HandedOver {
        request_id: RequestId,
        result: HandoverResult,
    },
    Desktops {
        request_id: RequestId,
        desktops: Vec<DesktopState>,
    },
    DesktopStarted {
        request_id: RequestId,
        result: StartDesktopResult,
    },
    DesktopEnded {
        request_id: RequestId,
        result: EndDesktopResult,
    },
    LaunchPrepared {
        request_id: RequestId,
        result: LaunchEnvironment,
    },
    Error {
        request_id: Option<RequestId>,
        error: ProtocolError,
    },
}

impl ServerMessage {
    /// Correlates this response with a client request when one was decoded.
    pub const fn request_id(&self) -> Option<RequestId> {
        match self {
            Self::Connected { request_id, .. }
            | Self::Observed { request_id, .. }
            | Self::Acted { request_id, .. }
            | Self::Queried { request_id, .. }
            | Self::Stopped { request_id, .. }
            | Self::HandedOver { request_id, .. }
            | Self::Desktops { request_id, .. }
            | Self::DesktopStarted { request_id, .. }
            | Self::DesktopEnded { request_id, .. }
            | Self::LaunchPrepared { request_id, .. } => Some(*request_id),
            Self::Error { request_id, .. } => *request_id,
        }
    }
}
