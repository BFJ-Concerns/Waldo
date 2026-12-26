//! MIME-typed clipboard execution through Wayland data-control.
//!
//! A [`ClipboardExecutor`] serves the clipboard of one desktop: it reaches
//! that desktop's compositor at the Wayland socket its
//! [`DesktopEndpoints`] name and no other, so a clipboard built for a
//! private desktop never reads or replaces the operator's.

mod paste_wait;
mod stable_offer;

use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
    thread,
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use waldo_action::{ActionExecution, ActionExecutionFailure, ActionExecutor};
use waldo_controller::{BackendCleanup, ExecutionToken};
use waldo_endpoints::DesktopEndpoints;
use waldo_protocol::{
    Action, ActionOutput, ActionRoute, ClipboardPreservationId, ConnectionId, DrivingSessionId,
    ErrorCode, ProtocolError, TextRoutePreference,
};

pub use paste_wait::PasteProgress;

const MAX_CLIPBOARD_BYTES: usize = 16 * 1024 * 1024;

/// The MIME types a temporary text paste is offered under, so text-only
/// consumers and X11 bridges each find a name they ask for.
const TEXT_MIME_TYPES: &[&str] = &[
    "text/plain;charset=utf-8",
    "text/plain",
    "UTF8_STRING",
    "STRING",
    "TEXT",
];

/// Returns the named Wayland seat used for the regular clipboard of the
/// desktop reached at `endpoints`.
pub fn regular_clipboard_seat(endpoints: &DesktopEndpoints) -> Result<String, ProtocolError> {
    stable_offer::probe(endpoints).map(|seat| seat.name)
}

/// Checks for a regular selection on the named seat without requesting any
/// MIME representation from its owner.
pub fn regular_clipboard_is_empty(
    endpoints: &DesktopEndpoints,
    seat: &str,
) -> Result<bool, ProtocolError> {
    stable_offer::selection_is_empty(&stable_offer::Seat {
        endpoints: endpoints.clone(),
        name: seat.to_owned(),
    })
}

/// Reads and owns the regular Wayland clipboard through data-control.
#[derive(Debug)]
pub struct ClipboardExecutor {
    seat: stable_offer::Seat,
    /// Shared with the thread that puts the clipboard back after a paste.
    preservation: Arc<Mutex<PreservationState>>,
}

/// Complete bounded clipboard contents retained while a temporary paste is served.
#[derive(Clone, Debug)]
pub struct ClipboardSnapshot {
    /// The seat the snapshot was read from, and so the one it restores.
    seat: stable_offer::Seat,
    sources: Vec<(String, Vec<u8>)>,
}

/// Clipboard contents and the selection generation they were read from.
pub struct PasteSnapshot {
    contents: ClipboardSnapshot,
    selection: Option<stable_offer::PasteSelection>,
    publication: Option<Result<stable_offer::Publication, ProtocolError>>,
}

impl PasteSnapshot {
    fn owner(&self) -> Result<&stable_offer::Publication, ProtocolError> {
        self.publication
            .as_ref()
            .ok_or_else(|| ProtocolError::internal("no temporary paste offer is active"))?
            .as_ref()
            .map_err(Clone::clone)
    }
}

fn unconfirmed_paste_restore() -> ProtocolError {
    ProtocolError::backend_failure(
        "the temporary clipboard worker ended before ownership could be established",
        false,
    )
}

#[derive(Debug, Default)]
struct PreservationState {
    next_id: u64,
    guard: Option<PreservationGuard>,
    fallback_restore: Option<ClipboardSnapshot>,
    pending_paste_restore: Option<PendingPasteRestore>,
    published_restore: Option<ClipboardSnapshot>,
    publication: Option<stable_offer::Publication>,
    /// A failed restoration of the operator's clipboard; mutation is blocked
    /// until restoration succeeds or the lease ends.
    failure: Option<ProtocolError>,
    /// An offer that stopped being served and that this lease has nothing to
    /// restore for: an ordinary write's, or a clipboard an earlier lease put
    /// back. It blocks nothing and is cleared by the next write.
    publication_failure: Option<ProtocolError>,
}

#[derive(Debug)]
struct PendingPasteRestore {
    snapshot: ClipboardSnapshot,
    owner: Result<stable_offer::Publication, ProtocolError>,
}

impl PreservationState {
    /// The offer of a paste after which the clipboard is still to be put back.
    fn awaited_paste(&self) -> Option<&stable_offer::Publication> {
        self.pending_paste_restore.as_ref()?.owner.as_ref().ok()
    }

    /// The active guard, where `preservation_id` names it and the batch
    /// asking is its owner's, in the driving session that took it, and has
    /// not been stopped. Restoring and keeping a guard take this one rule.
    fn authorised_guard(
        &self,
        preservation_id: ClipboardPreservationId,
        cancellation: &ExecutionToken,
    ) -> Result<&PreservationGuard, ActionExecutionFailure> {
        let guard = self.guard.as_ref().ok_or_else(|| {
            ActionExecutionFailure::not_executed(ProtocolError::invalid_request(
                "no clipboard preservation guard is active",
            ))
        })?;
        if guard.owner != cancellation.owner() || guard.session != cancellation.driving_session() {
            return Err(ActionExecutionFailure::not_executed(ProtocolError {
                code: ErrorCode::NotLeaseOwner,
                message: "clipboard preservation guard belongs to another driving session".into(),
                retryable: false,
            }));
        }
        if guard.id != preservation_id {
            return Err(ActionExecutionFailure::not_executed(
                ProtocolError::invalid_request(format!(
                    "clipboard preservation {} is not active: the guard this driving session holds is {}, whose identifier its clipboard_preserve receipt gave",
                    preservation_id.get(),
                    guard.id.get()
                )),
            ));
        }
        if cancellation.is_cancelled() {
            return Err(ActionExecutionFailure::not_executed(cancelled()));
        }
        Ok(guard)
    }

    /// Records a successful restoration of `snapshot`, published by
    /// `publication` when it was not empty. The restored clipboard replaces
    /// whatever a paste left to restore, so that restoration is dropped with
    /// its temporary offer rather than tried again, or reported, at the
    /// lease's end.
    fn record_restoration(
        &mut self,
        snapshot: ClipboardSnapshot,
        publication: Option<stable_offer::Publication>,
    ) {
        self.guard = None;
        self.fallback_restore = None;
        self.pending_paste_restore = None;
        self.published_restore = publication.as_ref().map(|_| snapshot);
        self.publication = publication;
        self.failure = None;
        self.publication_failure = None;
    }
}

#[derive(Debug)]
struct PreservationGuard {
    id: ClipboardPreservationId,
    owner: ConnectionId,
    session: DrivingSessionId,
    snapshot: ClipboardSnapshot,
}

impl ClipboardExecutor {
    /// Probes the seat and data-control protocol of the desktop reached at
    /// `endpoints` before advertising support.
    pub fn initialise(endpoints: &DesktopEndpoints) -> Result<Self, ProtocolError> {
        Ok(Self {
            seat: stable_offer::probe(endpoints)?,
            preservation: Arc::default(),
        })
    }

    /// Reads every advertised MIME representation for later restoration.
    pub fn snapshot(&self) -> Result<ClipboardSnapshot, ProtocolError> {
        self.ensure_mutation_allowed()?;
        let sources = stable_offer::snapshot(&self.seat, MAX_CLIPBOARD_BYTES)?;
        for (mime_type, _) in &sources {
            validate_mime_type(mime_type)?;
        }
        Ok(ClipboardSnapshot {
            seat: self.seat.clone(),
            sources,
        })
    }

    pub fn snapshot_for_paste(
        &self,
        cancellation: &ExecutionToken,
    ) -> Result<PasteSnapshot, ProtocolError> {
        self.finish_earlier_paste(cancellation)?;
        self.ensure_mutation_allowed()?;
        let (sources, selection) =
            stable_offer::snapshot_for_paste(&self.seat, MAX_CLIPBOARD_BYTES, cancellation)?;
        for (mime_type, _) in &sources {
            validate_mime_type(mime_type)?;
        }
        Ok(PasteSnapshot {
            contents: ClipboardSnapshot {
                seat: self.seat.clone(),
                sources,
            },
            selection: Some(selection),
            publication: None,
        })
    }

    /// Offers temporary text until restoration, after checking the original
    /// selection is still current.
    pub fn offer_paste_text(
        &self,
        text: &str,
        snapshot: &mut PasteSnapshot,
        cancellation: &ExecutionToken,
    ) -> Result<(), ActionExecutionFailure> {
        self.ensure_mutation_allowed()
            .map_err(ActionExecutionFailure::not_executed)?;
        let representations =
            temporary_text_representations(text).map_err(ActionExecutionFailure::not_executed)?;
        if snapshot.contents.seat != self.seat {
            return Err(ActionExecutionFailure::not_executed(
                ProtocolError::invalid_request("the paste snapshot belongs to another clipboard"),
            ));
        }
        let selection = snapshot.selection.take().ok_or_else(|| {
            ActionExecutionFailure::not_executed(ProtocolError::internal(
                "the paste snapshot was already used",
            ))
        })?;
        let result =
            stable_offer::publish_temporary(&self.seat, representations, selection, cancellation);
        self.record_paste_publication(snapshot, result)
    }

    fn record_paste_publication(
        &self,
        snapshot: &mut PasteSnapshot,
        result: Result<stable_offer::Publication, (ProtocolError, bool)>,
    ) -> Result<(), ActionExecutionFailure> {
        let publication = match result {
            Ok(publication) => publication,
            Err((error, false)) => return Err(ActionExecutionFailure::not_executed(error)),
            Err((error, true)) => {
                snapshot.publication = Some(Err(error.clone()));
                return Err(ActionExecutionFailure::indeterminate(
                    ActionRoute::Clipboard,
                    error,
                ));
            }
        };
        snapshot.publication = Some(Ok(publication.clone()));
        self.replace_publication(Some(publication), None)
            .map_err(|error| ActionExecutionFailure::indeterminate(ActionRoute::Clipboard, error))
    }

    /// Verifies that the compositor still holds this paste's temporary offer.
    pub fn confirm_paste_offer(
        &self,
        snapshot: &PasteSnapshot,
        cancellation: &ExecutionToken,
    ) -> Result<(), ProtocolError> {
        snapshot.owner()?.confirm_temporary(cancellation)
    }

    /// The last step before the paste chord: checks for a loss the publication
    /// worker has observed since confirmation, and starts the time that the
    /// application has to ask for the text. From here on the earlier clipboard
    /// is put back only once the text was seen in it or that time is up.
    pub fn expect_paste(&self, snapshot: &PasteSnapshot) -> Result<(), ProtocolError> {
        let owner = snapshot.owner()?;
        owner.check_temporary()?;
        owner.start_paste();
        Ok(())
    }

    /// Starts the application's time afresh now that the chord has gone out,
    /// which a slow compositor can hold up.
    pub fn paste_sent(&self, snapshot: &PasteSnapshot) {
        if let Ok(owner) = snapshot.owner() {
            owner.start_paste();
        }
    }

    /// Records that the text was seen in the application, which then has no
    /// more need of the offer.
    pub fn paste_arrived(&self, snapshot: &PasteSnapshot) {
        if let Ok(owner) = snapshot.owner() {
            owner.finish_paste();
        }
    }

    /// Restores only while the paste still owns the clipboard. Where the
    /// application may yet ask for the text, that is done in the background
    /// once its time is up, and whatever uses the clipboard before then waits
    /// for it. A failure there blocks the clipboard and is reported as the
    /// lease ends, as one here is. Stop leaves the snapshot for lease cleanup
    /// if restoration cannot finish here.
    pub fn restore_paste(
        &self,
        snapshot: PasteSnapshot,
        cancellation: &ExecutionToken,
    ) -> Result<(), ProtocolError> {
        if snapshot.contents.seat != self.seat {
            return Err(ProtocolError::invalid_request(
                "the paste snapshot belongs to another clipboard",
            ));
        }
        let Some(owner) = snapshot.publication else {
            return Ok(());
        };
        let mut state = self.preservation.lock().map_err(|_| {
            ProtocolError::internal("clipboard preservation state lock is poisoned")
        })?;
        let awaited = owner
            .as_ref()
            .ok()
            .filter(|owner| !cancellation.is_cancelled() && !owner.paste_progress().over)
            .cloned();
        state.pending_paste_restore = Some(PendingPasteRestore {
            snapshot: snapshot.contents,
            owner,
        });
        if let Some(owner) = awaited {
            let preservation = Arc::clone(&self.preservation);
            let cancellation = cancellation.clone();
            thread::spawn(move || {
                // What goes wrong is kept in the state for whoever is next.
                let _ = Self::restore_after_paste(&preservation, &owner, &cancellation);
            });
            return Ok(());
        }
        Self::restore_pending_paste(
            &mut state,
            Some(cancellation),
            stable_offer::restore_if_owned,
        )
    }

    /// Puts the clipboard back after the paste that `owner` offers, once that
    /// owes its application nothing more. A Stop leaves it to the lease's end.
    fn restore_after_paste(
        preservation: &Mutex<PreservationState>,
        owner: &stable_offer::Publication,
        cancellation: &ExecutionToken,
    ) -> Result<(), ProtocolError> {
        owner.wait_for_application(Some(cancellation));
        if cancellation.is_cancelled() {
            return Err(cancelled());
        }
        let mut state = preservation.lock().map_err(|_| {
            ProtocolError::internal("clipboard preservation state lock is poisoned")
        })?;
        if !state
            .awaited_paste()
            .is_some_and(|pending| pending.is(owner))
        {
            return Ok(());
        }
        Self::restore_pending_paste(
            &mut state,
            Some(cancellation),
            stable_offer::restore_if_owned,
        )
    }

    /// Has the clipboard put back after an earlier paste before anything else
    /// uses it. Only a Stop is an error here: a failure to put it back blocks
    /// what it has to by itself.
    fn finish_earlier_paste(&self, cancellation: &ExecutionToken) -> Result<(), ProtocolError> {
        let earlier = self
            .preservation
            .lock()
            .ok()
            .and_then(|state| state.awaited_paste().cloned());
        if let Some(owner) = earlier {
            let _ = Self::restore_after_paste(&self.preservation, &owner, cancellation);
        }
        if cancellation.is_cancelled() {
            return Err(cancelled());
        }
        Ok(())
    }

    fn restore_pending_paste(
        state: &mut PreservationState,
        cancellation: Option<&ExecutionToken>,
        restore: impl FnOnce(
            &stable_offer::Seat,
            &[(String, Vec<u8>)],
            &stable_offer::Publication,
            Option<&ExecutionToken>,
        )
            -> Result<Option<stable_offer::Publication>, (ProtocolError, bool)>,
    ) -> Result<(), ProtocolError> {
        let Some(mut pending) = state.pending_paste_restore.take() else {
            return Ok(());
        };
        if let Ok(owner) = &pending.owner {
            let restored = if owner.ownership_unrecoverable() {
                Err((unconfirmed_paste_restore(), true))
            } else if cancellation.is_some_and(ExecutionToken::is_cancelled) {
                Err((cancelled(), false))
            } else {
                restore(
                    &pending.snapshot.seat,
                    &pending.snapshot.sources,
                    owner,
                    cancellation,
                )
            };
            match restored {
                Ok(replacement) => {
                    state.publication = replacement;
                    state.published_restore = state.publication.as_ref().map(|_| pending.snapshot);
                    state.failure = None;
                    state.publication_failure = None;
                    return Ok(());
                }
                Err((error, attempted)) => {
                    if attempted || owner.ownership_unrecoverable() || cancellation.is_none() {
                        let mut error = error;
                        if let Err(withdrawal) = owner.withdraw_temporary() {
                            error.message.push_str(&format!(". {}", withdrawal.message));
                        }
                        pending.owner = Err(error);
                    } else {
                        state.pending_paste_restore = Some(pending);
                        state.failure = Some(error.clone());
                        return Err(error);
                    }
                }
            }
        }

        // Keep the failure for lease cleanup when the action gives up.
        // At lease end discard snapshots that can no longer be restored
        // safely and unblock clipboard writes for the next lease.
        state.publication = None;
        state.published_restore = None;
        let cause = pending.owner.as_ref().unwrap_err();
        let mut message = format!(
            "exact clipboard restoration could not be confirmed: {}",
            cause.message
        );
        if cancellation.is_some() {
            state.pending_paste_restore = Some(pending);
        } else {
            message.push_str(". The saved clipboard was discarded");
            // These snapshots have no ownership proof either. Retire them
            // before another lease can restore them over a newer selection.
            if state.guard.take().is_some() {
                message.push_str(". The clipboard preservation guard was released without restoring its snapshot");
            }
            if state.fallback_restore.take().is_some() {
                message.push_str(". A deferred clipboard restoration was also discarded");
            }
        }
        let error = ProtocolError::backend_failure(message, false);
        state.failure = cancellation.map(|_| error.clone());
        Err(error)
    }

    /// How far the paste whose text is on offer has come.
    pub fn paste_progress(&self) -> Result<PasteProgress, ProtocolError> {
        let state = self.preservation.lock().map_err(|_| {
            ProtocolError::internal("clipboard preservation state lock is poisoned")
        })?;
        let publication = state
            .publication
            .as_ref()
            .ok_or_else(|| ProtocolError::internal("no temporary paste offer is active"))?;
        match publication.failure() {
            Some(error) => Err(ProtocolError::backend_failure(
                format!("serve temporary paste text: {}", error.message),
                error.retryable,
            )),
            None => Ok(publication.paste_progress()),
        }
    }

    /// Restores every MIME representation captured before a temporary paste.
    fn restore_snapshot(
        snapshot: &ClipboardSnapshot,
    ) -> Result<Option<stable_offer::Publication>, ProtocolError> {
        if snapshot.sources.is_empty() {
            stable_offer::clear(&snapshot.seat).map_err(|error| {
                ProtocolError::backend_failure(
                    format!("restore empty Wayland clipboard: {}", error.message),
                    error.retryable,
                )
            })?;
            return Ok(None);
        }
        stable_offer::publish(&snapshot.seat, snapshot.sources.clone())
            .map(Some)
            .map_err(|error| {
                ProtocolError::backend_failure(
                    format!(
                        "restore ordered Wayland clipboard contents: {}",
                        error.message
                    ),
                    error.retryable,
                )
            })
    }

    fn read(
        &self,
        mime_type: &str,
        cancellation: &ExecutionToken,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        validate_mime_type(mime_type).map_err(ActionExecutionFailure::not_executed)?;
        // The receipt names the type the bytes were offered under, which is
        // not always the one asked for.
        let (mime_type, data) =
            stable_offer::read(&self.seat, mime_type, MAX_CLIPBOARD_BYTES, cancellation)
                .map_err(ActionExecutionFailure::not_executed)?;
        Ok(ActionExecution {
            route: ActionRoute::Clipboard,
            output: Some(ActionOutput::Clipboard {
                text: clipboard_text(&mime_type, &data),
                data_base64: BASE64.encode(data),
                mime_type,
            }),
        })
    }

    /// Publishes a clipboard write's representations, in order, as Waldo's
    /// own offer. A single-type write is the same offer with one entry.
    fn write<'a>(
        &self,
        representations: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        self.ensure_mutation_allowed()
            .map_err(ActionExecutionFailure::not_executed)?;
        let representations = decode_representations(representations, MAX_CLIPBOARD_BYTES)
            .map_err(ActionExecutionFailure::not_executed)?;
        let publication = stable_offer::publish(&self.seat, representations).map_err(|error| {
            ActionExecutionFailure::indeterminate(
                ActionRoute::Clipboard,
                ProtocolError::backend_failure(
                    format!("write Wayland clipboard: {}", error.message),
                    error.retryable,
                ),
            )
        })?;
        self.replace_publication(Some(publication), None)
            .map_err(|error| {
                ActionExecutionFailure::indeterminate(ActionRoute::Clipboard, error)
            })?;
        Ok(ActionRoute::Clipboard.into())
    }

    fn preserve(
        &self,
        cancellation: &ExecutionToken,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        if cancellation.is_cancelled() {
            return Err(ActionExecutionFailure::not_executed(cancelled()));
        }
        {
            let state = self.preservation.lock().map_err(|_| {
                ActionExecutionFailure::not_executed(ProtocolError::internal(
                    "clipboard preservation state lock is poisoned",
                ))
            })?;
            if let Some(error) = &state.failure {
                return Err(ActionExecutionFailure::not_executed(blocked_by_restore(
                    error,
                )));
            }
            if state.guard.is_some() {
                return Err(ActionExecutionFailure::not_executed(
                    ProtocolError::invalid_request(
                        "this driving session already owns a clipboard preservation guard",
                    ),
                ));
            }
        }

        let snapshot = self
            .snapshot()
            .map_err(ActionExecutionFailure::not_executed)?;
        if cancellation.is_cancelled() {
            return Err(ActionExecutionFailure::not_executed(cancelled()));
        }
        let mut state = self.preservation.lock().map_err(|_| {
            ActionExecutionFailure::not_executed(ProtocolError::internal(
                "clipboard preservation state lock is poisoned",
            ))
        })?;
        if state.guard.is_some() {
            return Err(ActionExecutionFailure::not_executed(
                ProtocolError::invalid_request(
                    "this driving session already owns a clipboard preservation guard",
                ),
            ));
        }
        state.next_id = state.next_id.checked_add(1).ok_or_else(|| {
            ActionExecutionFailure::not_executed(ProtocolError::internal(
                "clipboard preservation identifier space exhausted",
            ))
        })?;
        let id = ClipboardPreservationId::new(state.next_id);
        state.guard = Some(PreservationGuard {
            id,
            owner: cancellation.owner(),
            session: cancellation.driving_session(),
            snapshot,
        });
        Ok(ActionExecution {
            route: ActionRoute::Clipboard,
            output: Some(ActionOutput::ClipboardPreservation {
                preservation_id: id,
            }),
        })
    }

    fn restore_guard(
        &self,
        preservation_id: ClipboardPreservationId,
        cancellation: &ExecutionToken,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        self.restore_guard_with(preservation_id, cancellation, Self::restore_snapshot)
    }

    fn restore_guard_with(
        &self,
        preservation_id: ClipboardPreservationId,
        cancellation: &ExecutionToken,
        restore: impl FnOnce(
            &ClipboardSnapshot,
        ) -> Result<Option<stable_offer::Publication>, ProtocolError>,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        let mut state = self.preservation.lock().map_err(|_| {
            ActionExecutionFailure::not_executed(ProtocolError::internal(
                "clipboard preservation state lock is poisoned",
            ))
        })?;
        let snapshot = state
            .authorised_guard(preservation_id, cancellation)?
            .snapshot
            .clone();
        let result = restore(&snapshot);
        match result {
            Ok(publication) => {
                state.record_restoration(snapshot, publication);
                Ok(ActionRoute::Clipboard.into())
            }
            Err(error) => {
                state.failure = Some(error.clone());
                Err(ActionExecutionFailure::indeterminate(
                    ActionRoute::Clipboard,
                    error,
                ))
            }
        }
    }

    fn keep_guard(
        &self,
        preservation_id: ClipboardPreservationId,
        cancellation: &ExecutionToken,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        let mut state = self.preservation.lock().map_err(|_| {
            ActionExecutionFailure::not_executed(ProtocolError::internal(
                "clipboard preservation state lock is poisoned",
            ))
        })?;
        Self::promote_publication_failure(&mut state);
        state.authorised_guard(preservation_id, cancellation)?;
        if let Some(error) = &state.failure {
            return Err(ActionExecutionFailure::not_executed(blocked_by_restore(
                error,
            )));
        }
        state.guard = None;
        Ok(ActionRoute::Clipboard.into())
    }

    /// Whether the clipboard's contents are still served by the offer this
    /// executor published last. False once another owner has replaced it, the
    /// compositor has gone or nothing was published.
    pub fn is_serving(&self) -> bool {
        self.preservation
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .publication
            .as_ref()
            .is_some_and(stable_offer::Publication::is_serving)
    }

    /// Restores a temporary-paste snapshot and retains it after uncertain failure.
    pub fn restore_temporary(&self, snapshot: ClipboardSnapshot) -> Result<(), ProtocolError> {
        match Self::restore_snapshot(&snapshot) {
            Ok(publication) => {
                self.replace_publication(
                    publication.clone(),
                    publication.as_ref().map(|_| snapshot),
                )?;
                Ok(())
            }
            Err(error) => {
                let mut state = self
                    .preservation
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if state
                    .publication
                    .as_ref()
                    .is_some_and(stable_offer::Publication::is_temporary)
                {
                    state.publication = None;
                }
                if state.guard.is_none() {
                    state.fallback_restore = Some(snapshot);
                }
                state.failure = Some(error.clone());
                Err(error)
            }
        }
    }

    /// Waits out what a paste still owes its application, which can come to
    /// the chord after a Stop or the end of the batch. Nothing is
    /// locked meanwhile, so the clipboard's state can still be asked for.
    fn wait_for_pending_paste(&self) {
        let owner = self
            .preservation
            .lock()
            .ok()
            .and_then(|state| state.awaited_paste().cloned());
        if let Some(owner) = owner {
            owner.wait_for_application(None);
        }
    }

    /// Retries snapshot restoration. A pending paste without confirmed
    /// ownership gives up its saved contents at this boundary.
    fn cleanup_with(
        &self,
        restore: impl FnOnce(
            &ClipboardSnapshot,
        ) -> Result<Option<stable_offer::Publication>, ProtocolError>,
    ) -> Result<(), CleanupFailure> {
        self.wait_for_pending_paste();
        let mut state = self.preservation.lock().map_err(|_| {
            CleanupFailure::Unconfirmed(ProtocolError::internal(
                "clipboard preservation state lock is poisoned",
            ))
        })?;
        Self::restore_pending_paste(&mut state, None, stable_offer::restore_if_owned)
            .map_err(CleanupFailure::Unconfirmed)?;
        Self::promote_publication_failure(&mut state);
        let snapshot = state
            .guard
            .as_ref()
            .map(|guard| &guard.snapshot)
            .or(state.fallback_restore.as_ref());
        let Some(snapshot) = snapshot.cloned() else {
            return Ok(());
        };
        match restore(&snapshot) {
            Ok(publication) => {
                state.record_restoration(snapshot, publication);
                Ok(())
            }
            Err(error) => {
                state.failure = Some(error.clone());
                Err(CleanupFailure::Restoration(error))
            }
        }
    }

    /// Gives up every clipboard the ended lease had saved, with the failure
    /// to put it back, and leaves alone what is on the clipboard now.
    ///
    /// A failure to restore refuses writes so that the lease which met it
    /// cannot bury what it still has to put back. Past the lease that serves
    /// nobody. The next driver would be refused for a failure not its own,
    /// with no step to clear it, since a guard answers only to the session
    /// that took it. And a later try could not tell whether the person has
    /// copied something since, and would put the old contents over it. So the
    /// saved contents go with the lease, as a paste's do when it cannot show
    /// that the clipboard is still its own, and the lease's own report tells
    /// of the loss.
    ///
    /// A clipboard that was put back, and that Waldo goes on serving, stays
    /// on offer. Should that offer fail later it is reported as a write's is,
    /// without refusing anything, for the same reasons.
    fn forget_saved_clipboards(&self) {
        // A poisoned state refuses writes until the controller restarts,
        // whatever it holds.
        let Ok(mut state) = self.preservation.lock() else {
            return;
        };
        state.guard = None;
        state.fallback_restore = None;
        state.pending_paste_restore = None;
        state.published_restore = None;
        state.failure = None;
    }

    /// Returns a payload-free marker for an unresolved restoration failure,
    /// which blocks clipboard mutation.
    pub fn limitation(&self) -> Option<String> {
        let (mut state, poisoned) = match self.preservation.lock() {
            Ok(state) => (state, false),
            Err(poisoned) => (poisoned.into_inner(), true),
        };
        Self::promote_publication_failure(&mut state);
        if let Some(error) = &state.failure {
            if state
                .pending_paste_restore
                .as_ref()
                .is_some_and(|pending| pending.owner.is_err())
            {
                return Some(format!(
                    "clipboard mutation is blocked until the driving lease ends: {}",
                    error.message,
                ));
            }
            return Some(restoration_limitation(error));
        }
        poisoned.then(|| {
            "clipboard preservation state is poisoned; clipboard mutation stays blocked until the controller restarts".to_owned()
        })
    }

    /// Returns a payload-free note that what Waldo last offered, a write or a
    /// clipboard an earlier lease put back, stopped being served. It blocks
    /// nothing; the next write replaces the offer.
    pub fn publication_caveat(&self) -> Option<String> {
        let mut state = self
            .preservation
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Self::promote_publication_failure(&mut state);
        state.publication_failure.as_ref().map(|error| {
            format!(
                "what Waldo last put on the clipboard is no longer offered: {}; the next clipboard write replaces it",
                error.message
            )
        })
    }

    fn ensure_mutation_allowed(&self) -> Result<(), ProtocolError> {
        let mut state = self.preservation.lock().map_err(|_| {
            ProtocolError::internal("clipboard preservation state lock is poisoned")
        })?;
        Self::promote_publication_failure(&mut state);
        match &state.failure {
            Some(error) => Err(blocked_by_restore(error)),
            None => Ok(()),
        }
    }

    fn replace_publication(
        &self,
        publication: Option<stable_offer::Publication>,
        published_restore: Option<ClipboardSnapshot>,
    ) -> Result<(), ProtocolError> {
        let mut state = self.preservation.lock().map_err(|_| {
            ProtocolError::internal("clipboard preservation state lock is poisoned")
        })?;
        Self::promote_publication_failure(&mut state);
        if let Some(error) = &state.failure {
            return Err(blocked_by_restore(error));
        }
        state.publication = publication;
        state.published_restore = published_restore;
        state.publication_failure = None;
        Ok(())
    }

    /// Moves a serving failure out of the current publication. A restored
    /// clipboard that stopped being served is a restoration failure, which
    /// blocks mutation; an ordinary write's is only reported.
    fn promote_publication_failure(state: &mut PreservationState) {
        // A paste's offer still to be replaced fails for one reader and goes
        // on being served to the others.
        if state.failure.is_some() || state.awaited_paste().is_some() {
            return;
        }
        let Some(error) = state
            .publication
            .as_ref()
            .and_then(stable_offer::Publication::failure)
        else {
            return;
        };
        state.publication = None;
        match state.published_restore.take() {
            Some(restore) => {
                if state.fallback_restore.is_none() {
                    state.fallback_restore = Some(restore);
                }
                state.failure = Some(error);
            }
            None => state.publication_failure = Some(error),
        }
    }
}

impl ActionExecutor for ClipboardExecutor {
    fn execute(
        &self,
        action: &Action,
        cancellation: &ExecutionToken,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        if cancellation.is_cancelled() {
            return Err(ActionExecutionFailure::not_executed(cancelled()));
        }
        self.finish_earlier_paste(cancellation)
            .map_err(ActionExecutionFailure::not_executed)?;
        match action {
            Action::ClipboardRead { mime_type } => self.read(mime_type, cancellation),
            Action::ClipboardWrite { .. } | Action::ClipboardWriteOffer { .. } => {
                self.write(written_representations(action).unwrap_or_default())
            }
            Action::ClipboardPreserve {} => self.preserve(cancellation),
            Action::ClipboardRestore { preservation_id } => {
                self.restore_guard(*preservation_id, cancellation)
            }
            Action::ClipboardKeep { preservation_id } => {
                self.keep_guard(*preservation_id, cancellation)
            }
            _ => Err(ActionExecutionFailure::not_executed(
                ProtocolError::unsupported_capability("this action has no clipboard route"),
            )),
        }
    }

    fn supports(&self, route: ActionRoute) -> bool {
        route == ActionRoute::Clipboard
    }

    fn limitation(&self, route: ActionRoute) -> Option<String> {
        (route == ActionRoute::Clipboard)
            .then(|| self.limitation())
            .flatten()
    }

    fn caveat(&self, route: ActionRoute) -> Option<String> {
        (route == ActionRoute::Clipboard)
            .then(|| self.publication_caveat())
            .flatten()
    }

    fn release_all(&self) -> Option<String> {
        self.release_for_lease_end().limitation()
    }

    fn release_for_lease_end(&self) -> BackendCleanup {
        let mut report = BackendCleanup::default();
        match self.cleanup_with(Self::restore_snapshot) {
            Ok(()) => {}
            Err(CleanupFailure::Unconfirmed(error)) => {
                report.clipboard = Some(self.limitation().unwrap_or(error.message));
            }
            Err(CleanupFailure::Restoration(error)) => {
                report.clipboard_restore = Some(format!(
                    "the saved clipboard could not be put back, and Waldo keeps it no longer than the driving lease: {}",
                    error.message
                ));
            }
        }
        report
    }

    fn forget_ended_lease(&self) {
        self.forget_saved_clipboards();
    }
}

#[derive(Debug)]
enum CleanupFailure {
    Unconfirmed(ProtocolError),
    Restoration(ProtocolError),
}

/// Validates the full advertised size and reports whether to offer STRING.
/// STRING is ISO Latin-1; all other text aliases carry UTF-8.
fn validate_temporary_text(text: &str) -> Result<bool, ProtocolError> {
    let latin1 = text.chars().all(|character| u32::from(character) <= 255);
    let count = TEXT_MIME_TYPES.len() - usize::from(!latin1);
    if text
        .len()
        .checked_mul(count)
        .is_none_or(|size| size > MAX_CLIPBOARD_BYTES)
    {
        return Err(ProtocolError::unsupported_capability(format!(
            "clipboard value exceeds Waldo's {MAX_CLIPBOARD_BYTES}-byte transfer limit"
        )));
    }
    Ok(latin1)
}

fn temporary_text_representations(text: &str) -> Result<Vec<(String, Vec<u8>)>, ProtocolError> {
    let latin1 = validate_temporary_text(text)?;
    Ok(TEXT_MIME_TYPES
        .iter()
        .filter(|mime| **mime != "STRING" || latin1)
        .map(|mime| {
            let bytes = if *mime == "STRING" {
                text.chars().map(|character| character as u8).collect()
            } else {
                text.as_bytes().to_vec()
            };
            ((*mime).to_owned(), bytes)
        })
        .collect())
}

/// Checks clipboard arguments without reading or changing the clipboard.
pub fn validate_action_shape(action: &Action) -> Result<(), ProtocolError> {
    match action {
        Action::Text {
            text,
            route: TextRoutePreference::ClipboardPaste,
        } => validate_temporary_text(text).map(|_| ()),
        Action::ClipboardRead { mime_type } => validate_mime_type(mime_type),
        _ => written_representations(action).map_or(Ok(()), |representations| {
            decode_representations(representations, MAX_CLIPBOARD_BYTES).map(|_| ())
        }),
    }
}

/// The MIME types and base64 data a clipboard write or offer write offers,
/// in order, or `None` for any other action, a paste and a restore among
/// them, which change the clipboard by paths of their own.
fn written_representations(action: &Action) -> Option<Vec<(&str, &str)>> {
    match action {
        Action::ClipboardWrite {
            mime_type,
            data_base64,
        } => Some(vec![(mime_type.as_str(), data_base64.as_str())]),
        Action::ClipboardWriteOffer { representations } => Some(
            representations
                .iter()
                .map(|representation| {
                    (
                        representation.mime_type.as_str(),
                        representation.data_base64.as_str(),
                    )
                })
                .collect(),
        ),
        _ => None,
    }
}

/// Decodes text only when the offer names an encoding we can interpret
/// exactly. The original bytes remain available for every MIME type.
fn clipboard_text(mime_type: &str, data: &[u8]) -> Option<String> {
    let text = decode_clipboard_text(mime_type, data)?;
    // The receipt also contains base64 and can include an observation.
    // Control characters can expand to six bytes each in the JSON frame.
    let json_bytes: usize = text
        .bytes()
        .map(|byte| match byte {
            b'"' | b'\\' | b'\t' | b'\r' | b'\n' | 8 | 12 => 2,
            0..=31 => 6,
            _ => 1,
        })
        .sum();
    (json_bytes <= MAX_CLIPBOARD_BYTES).then_some(text)
}

fn decode_clipboard_text(mime_type: &str, data: &[u8]) -> Option<String> {
    if mime_type == "STRING" {
        return Some(data.iter().copied().map(char::from).collect());
    }
    if matches!(mime_type, "UTF8_STRING" | "TEXT") {
        return std::str::from_utf8(data).ok().map(str::to_owned);
    }

    let (media_type, parameters) = mime_type.split_once(';').unwrap_or((mime_type, ""));
    let (top_level, subtype) = media_type.trim().split_once('/')?;
    if !top_level.eq_ignore_ascii_case("text") || subtype.is_empty() {
        return None;
    }
    let mut quoted = false;
    let mut escaped = false;
    let charset = parameters
        .split(|character| {
            if escaped {
                escaped = false;
                return false;
            }
            match character {
                '\\' if quoted => escaped = true,
                '"' => quoted = !quoted,
                ';' if !quoted => return true,
                _ => {}
            }
            false
        })
        .find_map(|parameter| {
            let (name, value) = parameter.split_once('=')?;
            name.trim()
                .eq_ignore_ascii_case("charset")
                .then(|| value.trim().trim_matches('"'))
        });
    match charset.map(str::to_ascii_lowercase).as_deref() {
        None | Some("utf-8" | "utf8") => std::str::from_utf8(data).ok().map(str::to_owned),
        Some("us-ascii" | "ascii") if data.is_ascii() => {
            std::str::from_utf8(data).ok().map(str::to_owned)
        }
        Some("iso-8859-1" | "latin1") => Some(data.iter().copied().map(char::from).collect()),
        _ => None,
    }
}

fn decode_representations<'a>(
    representations: impl IntoIterator<Item = (&'a str, &'a str)>,
    max_bytes: usize,
) -> Result<Vec<(String, Vec<u8>)>, ProtocolError> {
    let mut mime_types = HashSet::new();
    let mut decoded = Vec::new();
    let mut total = 0_usize;
    for (mime_type, data_base64) in representations {
        validate_mime_type(mime_type)?;
        if !mime_types.insert(mime_type) {
            return Err(ProtocolError::invalid_request(format!(
                "atomic clipboard offer repeats MIME type {mime_type}"
            )));
        }
        let data = BASE64.decode(data_base64).map_err(|error| {
            ProtocolError::invalid_request(format!(
                "clipboard data for {mime_type} is not valid base64: {error}"
            ))
        })?;
        total = total.saturating_add(data.len());
        if total > max_bytes {
            return Err(ProtocolError::invalid_request(format!(
                "clipboard data exceeds Waldo's {max_bytes}-byte transfer limit"
            )));
        }
        decoded.push((mime_type.to_owned(), data));
    }
    if decoded.is_empty() {
        return Err(ProtocolError::invalid_request(
            "an atomic clipboard offer requires at least one MIME representation",
        ));
    }
    Ok(decoded)
}

fn validate_mime_type(mime_type: &str) -> Result<(), ProtocolError> {
    if mime_type.is_empty() || mime_type.contains('\0') {
        return Err(ProtocolError::invalid_request(
            "clipboard MIME type must be non-empty and contain no NUL byte",
        ));
    }
    Ok(())
}

fn cancelled() -> ProtocolError {
    ProtocolError::cancelled("the action batch was cancelled before clipboard dispatch")
}

/// Payload-free marker for a restoration failure the clipboard is blocked on.
fn restoration_limitation(error: &ProtocolError) -> String {
    format!(
        "clipboard mutation is blocked until exact restoration succeeds or the driving lease ends: {}",
        error.message
    )
}

fn blocked_by_restore(error: &ProtocolError) -> ProtocolError {
    ProtocolError::unsupported_capability(format!(
        "clipboard mutation is blocked by an unresolved exact-restoration failure: {}",
        error.message
    ))
}

#[cfg(test)]
#[path = "../tests/support/desktop_directory.rs"]
mod desktop_directory;

#[cfg(test)]
mod tests {
    use std::{
        process::Command,
        sync::{Arc, Mutex},
        thread,
        time::{Duration, Instant},
    };

    use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
    use waldo_action::{ActionExecutionFailure, ActionExecutor};
    use waldo_controller::test_batch;
    use waldo_endpoints::DesktopEndpoints;
    use waldo_private_desktop::{DesktopSpec, PrivateDesktop};
    use waldo_protocol::{
        Action, ActionOutput, ClipboardPreservationId, ClipboardRepresentation, ConnectionId,
        DrivingSessionId, ErrorCode, ProtocolError,
    };

    use super::{
        ClipboardExecutor, ClipboardSnapshot, PreservationGuard, PreservationState,
        decode_representations, validate_mime_type,
    };

    fn poison_preservation(executor: &ClipboardExecutor) {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = executor.preservation.lock().unwrap();
            panic!("poison the preservation lock");
        }));
        assert!(executor.preservation.is_poisoned());
    }

    /// A seat on a desktop whose compositor does not exist, so that any
    /// clipboard operation that reaches Wayland fails without touching a
    /// session this test runs in.
    fn unreachable_seat(name: &str) -> super::stable_offer::Seat {
        super::stable_offer::Seat {
            endpoints: DesktopEndpoints::new(
                "/nonexistent/waldo-clipboard-test/wayland-0".into(),
                "/nonexistent/waldo-clipboard-test/niri.sock".into(),
                "unix:path=/nonexistent/waldo-clipboard-test/bus".into(),
            ),
            name: name.into(),
        }
    }

    fn live_endpoints() -> DesktopEndpoints {
        DesktopEndpoints::from_process_environment()
    }

    fn unused_seat_executor() -> ClipboardExecutor {
        ClipboardExecutor {
            seat: unreachable_seat("waldo-test-seat-that-does-not-exist"),
            preservation: Arc::default(),
        }
    }

    #[test]
    fn a_stop_while_a_read_waits_on_a_full_wayland_queue_reports_the_read_cancelled() {
        use nix::sys::socket::{Backlog, listen};
        use std::os::unix::net::{UnixListener, UnixStream};

        let directory =
            nix::unistd::mkdtemp(&std::env::temp_dir().join("waldo-clipboard-queue-XXXXXX"))
                .unwrap();
        let display = directory.join("wayland-0");
        let listener = UnixListener::bind(&display).unwrap();
        listen(&listener, Backlog::new(0).unwrap()).unwrap();
        let _queued = UnixStream::connect(&display).unwrap();
        let executor = ClipboardExecutor {
            seat: super::stable_offer::Seat {
                endpoints: DesktopEndpoints::new(
                    display,
                    directory.join("niri.sock"),
                    String::new(),
                ),
                name: "seat0".into(),
            },
            preservation: Arc::default(),
        };
        let token = test_batch::token();
        let retries = std::rc::Rc::new(std::cell::Cell::new(0));
        let counted = retries.clone();
        let stop = token.clone();
        super::stable_offer::ON_FULL_QUEUE.set(Some(Box::new(move || {
            counted.set(counted.get() + 1);
            stop.cancel();
        })));

        let result = executor.execute(
            &Action::ClipboardRead {
                mime_type: "text/plain".into(),
            },
            &token,
        );
        drop(listener);
        std::fs::remove_dir_all(directory).unwrap();

        assert!(
            matches!(
                &result,
                Err(ActionExecutionFailure::NotExecuted { error })
                    if error.code == ErrorCode::Cancelled
            ),
            "{result:?}"
        );
        // A wait that went on to its deadline would also end cancelled.
        assert_eq!(retries.get(), 1, "the wait went on after the Stop");
    }

    #[test]
    fn an_unacknowledged_paste_claim_is_indeterminate_and_reported_at_stop() {
        let executor = unused_seat_executor();
        let cancellation = &test_batch::token();
        let offer = vec![("text/plain".to_owned(), b"operator copy".to_vec())];
        let make_snapshot = || super::PasteSnapshot {
            contents: ClipboardSnapshot {
                seat: executor.seat.clone(),
                sources: offer.clone(),
            },
            selection: None,
            publication: None,
        };
        for attempted in [false, true] {
            let mut snapshot = make_snapshot();
            let failure = executor
                .record_paste_publication(
                    &mut snapshot,
                    Err((
                        ProtocolError::backend_failure("acknowledgement failed", true),
                        attempted,
                    )),
                )
                .unwrap_err();
            assert_eq!(
                matches!(failure, ActionExecutionFailure::Indeterminate { .. }),
                attempted
            );
            let restoration = executor.restore_paste(snapshot, cancellation);
            if attempted {
                assert!(
                    restoration
                        .unwrap_err()
                        .message
                        .contains("could not be confirmed")
                );
                let state = executor.preservation.lock().unwrap();
                assert_eq!(
                    state
                        .pending_paste_restore
                        .as_ref()
                        .unwrap()
                        .snapshot
                        .sources,
                    offer
                );
                drop(state);
                assert!(
                    executor
                        .limitation()
                        .unwrap()
                        .contains("until the driving lease ends")
                );
                let limitation = executor.release_all().unwrap();
                assert!(limitation.contains("acknowledgement failed"));
                assert!(!limitation.contains("operator copy"));
            } else {
                restoration.unwrap();
                assert_eq!(executor.release_all(), None);
            }
            assert!(executor.ensure_mutation_allowed().is_ok());
        }
    }

    #[test]
    fn uncertain_paste_cleanup_retires_the_leases_preservation_guard() {
        let mut controller = test_batch::controller();
        let desktop = controller.live_desktop();
        let authority = test_batch::begin(&mut controller, desktop);
        let owner = authority.session().owner();
        let cancellation = authority.cancellation();
        let executor = guarded_executor(owner, cancellation.driving_session());
        let snapshot = super::PasteSnapshot {
            contents: ClipboardSnapshot {
                seat: executor.seat.clone(),
                sources: vec![("text/plain".into(), b"copy before paste".to_vec())],
            },
            selection: None,
            publication: Some(Err(ProtocolError::backend_failure(
                "paste acknowledgement failed",
                true,
            ))),
        };
        executor.restore_paste(snapshot, cancellation).unwrap_err();

        controller.finish_execution(owner, Duration::ZERO);
        let cleanup = controller.begin_session_cleanup(desktop, owner).unwrap();
        let report = executor.release_for_lease_end();
        assert!(report.clipboard_restore.is_none());
        let limitation = report.clipboard.unwrap();
        controller.end_lease(cleanup);
        assert!(limitation.contains("paste acknowledgement failed"));
        assert!(limitation.contains("preservation guard"), "{limitation}");
        assert!(!limitation.contains("not retained evidence"));

        let next = test_batch::begin(&mut controller, desktop);
        let next_owner = next.session().owner();
        let failure = executor
            .execute(&Action::ClipboardPreserve {}, next.cancellation())
            .unwrap_err();
        // The test compositor does not exist. The request has passed the
        // preservation checks and reached the clipboard transport.
        assert!(failure.error().message.contains("connect to Wayland"));
        controller.finish_execution(next_owner, Duration::ZERO);
        let cleanup = controller
            .begin_session_cleanup(desktop, next_owner)
            .unwrap();
        executor
            .cleanup_with(|_| panic!("a later cleanup must never publish the old guard"))
            .unwrap();
        controller.end_lease(cleanup);
        assert!(executor.ensure_mutation_allowed().is_ok());
    }

    #[test]
    fn an_unacknowledged_restoration_remains_a_failure_even_after_the_temporary_offer_is_lost() {
        let executor = unused_seat_executor();
        let token = test_batch::token();
        let mut state = executor.preservation.lock().unwrap();
        state.pending_paste_restore = Some(super::PendingPasteRestore {
            snapshot: ClipboardSnapshot {
                seat: executor.seat.clone(),
                sources: vec![("text/plain".into(), b"prior text".to_vec())],
            },
            owner: Ok(super::stable_offer::Publication::replaced_for_test()),
        });
        let failure =
            ClipboardExecutor::restore_pending_paste(&mut state, Some(&token), |_, _, _, _| {
                Err((
                    ProtocolError::backend_failure("restore acknowledgement failed", true),
                    true,
                ))
            })
            .unwrap_err();
        assert!(failure.message.contains("restore acknowledgement failed"));
        assert!(state.pending_paste_restore.as_ref().unwrap().owner.is_err());
        drop(state);
        assert!(
            executor
                .release_all()
                .unwrap()
                .contains("restore acknowledgement failed")
        );
        assert!(executor.ensure_mutation_allowed().is_ok());
    }

    #[test]
    fn a_dead_temporary_worker_reports_the_loss_and_does_not_block_a_new_lease() {
        let executor = unused_seat_executor();
        let token = test_batch::token();
        let snapshot = super::PasteSnapshot {
            contents: ClipboardSnapshot {
                seat: executor.seat.clone(),
                sources: vec![("text/plain".into(), b"previous offer".to_vec())],
            },
            selection: None,
            publication: Some(Ok(super::stable_offer::Publication::failed(
                ProtocolError::backend_failure("Wayland clipboard worker went away", true),
            ))),
        };
        executor.preservation.lock().unwrap().fallback_restore = Some(snapshot.contents.clone());
        executor.restore_paste(snapshot, &token).unwrap_err();
        let limitation = executor.release_all().unwrap();
        assert!(limitation.contains("worker ended"));
        assert!(limitation.contains("deferred clipboard restoration"));
        assert!(executor.ensure_mutation_allowed().is_ok());
        executor
            .cleanup_with(|_| panic!("a later cleanup must never publish the discarded fallback"))
            .unwrap();
    }

    #[test]
    #[ignore = "requires Niri, Xvfb, AT-SPI and a systemd user manager"]
    fn a_selection_request_without_acknowledgement_is_indeterminate() {
        use super::stable_offer::LOSE_SELECTION_ACKNOWLEDGEMENT;

        let root = super::desktop_directory::DesktopDirectory::new();
        let desktop =
            PrivateDesktop::start(&DesktopSpec::in_directory(root.desktop_path())).unwrap();
        let executor = ClipboardExecutor::initialise(desktop.endpoints()).unwrap();
        let cancellation = &test_batch::token();
        let write = Action::ClipboardWrite {
            mime_type: "text/plain".into(),
            data_base64: "cHJpb3I=".into(),
        };

        let mut snapshot = executor.snapshot_for_paste(cancellation).unwrap();
        LOSE_SELECTION_ACKNOWLEDGEMENT.set(true);
        let failure = executor
            .offer_paste_text("temporary", &mut snapshot, cancellation)
            .unwrap_err();
        assert!(matches!(
            failure,
            ActionExecutionFailure::Indeterminate { .. }
        ));
        assert!(
            failure
                .error()
                .message
                .contains("acknowledge ordered clipboard publication")
        );
        executor.restore_paste(snapshot, cancellation).unwrap_err();
        assert!(
            executor
                .release_all()
                .unwrap()
                .contains("acknowledge ordered clipboard publication")
        );

        for original_is_empty in [true, false] {
            if original_is_empty {
                super::stable_offer::clear(&executor.seat).unwrap();
            } else {
                executor.execute(&write, cancellation).unwrap();
            }
            let mut snapshot = executor.snapshot_for_paste(cancellation).unwrap();
            executor
                .offer_paste_text("temporary", &mut snapshot, cancellation)
                .unwrap();
            LOSE_SELECTION_ACKNOWLEDGEMENT.set(true);
            let failure = executor.restore_paste(snapshot, cancellation).unwrap_err();
            let operation = if original_is_empty {
                "clear the clipboard"
            } else {
                "acknowledge ordered clipboard publication"
            };
            assert!(failure.message.contains(operation), "{failure:?}");
            let state = executor.preservation.lock().unwrap();
            assert!(state.pending_paste_restore.as_ref().unwrap().owner.is_err());
            drop(state);
            assert!(executor.release_all().unwrap().contains(operation));
        }
        assert_eq!(desktop.end(), None);
    }

    #[test]
    #[ignore = "requires Niri, Xvfb, AT-SPI and a systemd user manager"]
    fn stop_restores_or_withdraws_the_temporary_offer_before_the_next_lease() {
        let root = super::desktop_directory::DesktopDirectory::new();
        let desktop =
            PrivateDesktop::start(&DesktopSpec::in_directory(root.desktop_path())).unwrap();
        let executor = ClipboardExecutor::initialise(desktop.endpoints()).unwrap();
        let mut controller = test_batch::controller();
        let session = controller.live_desktop();
        let write = Action::ClipboardWrite {
            mime_type: "text/plain".into(),
            data_base64: "cHJpb3I=".into(),
        };
        let read = Action::ClipboardRead {
            mime_type: "text/plain".into(),
        };

        let replacement = ClipboardExecutor::initialise(desktop.endpoints()).unwrap();
        for (probe_unavailable, replacement_arrives) in
            [(false, false), (true, false), (true, true)]
        {
            let authority = test_batch::begin(&mut controller, session);
            let connection = authority.session().owner();
            let cancellation = authority.cancellation();
            executor.execute(&write, cancellation).unwrap();
            if probe_unavailable {
                executor
                    .execute(&Action::ClipboardPreserve {}, cancellation)
                    .unwrap();
            }
            let mut snapshot = executor.snapshot_for_paste(cancellation).unwrap();
            executor
                .offer_paste_text("temporary", &mut snapshot, cancellation)
                .unwrap();
            executor
                .confirm_paste_offer(&snapshot, cancellation)
                .unwrap();
            if probe_unavailable {
                snapshot
                    .publication
                    .as_mut()
                    .unwrap()
                    .as_mut()
                    .unwrap()
                    .refuse_ownership_probes_for_test();
            }
            // Holding a handle keeps the serving worker alive unless cleanup
            // actively shuts down its connection.
            let publication = snapshot
                .publication
                .as_ref()
                .unwrap()
                .as_ref()
                .unwrap()
                .clone();
            cancellation.cancel();
            assert_eq!(
                executor
                    .restore_paste(snapshot, cancellation)
                    .unwrap_err()
                    .code,
                ErrorCode::Cancelled
            );
            controller.finish_execution(connection, Duration::ZERO);
            let cleanup = controller
                .begin_session_cleanup(session, connection)
                .unwrap();
            let limitation = if replacement_arrives {
                let mut state = executor.preservation.lock().unwrap();
                let error =
                    ClipboardExecutor::restore_pending_paste(&mut state, None, |seat, _, _, _| {
                        // A replacement arrives while the cleanup attempt still
                        // has no ownership proof. It must survive abandonment.
                        replacement
                            .replace_publication(
                                Some(
                                    super::stable_offer::publish(
                                        seat,
                                        vec![("text/plain".into(), b"new offer".to_vec())],
                                    )
                                    .unwrap(),
                                ),
                                None,
                            )
                            .unwrap();
                        Err((
                            ProtocolError::backend_failure("ownership check failed", true),
                            false,
                        ))
                    })
                    .unwrap_err();
                Some(error.message)
            } else {
                executor.release_all()
            };
            controller.end_lease(cleanup);
            if probe_unavailable {
                let limitation = limitation.unwrap();
                assert!(limitation.contains("ownership check"));
                assert!(limitation.contains("saved clipboard was discarded"));
                assert!(limitation.contains("preservation guard"));
            } else {
                assert_eq!(limitation, None);
            }
            if probe_unavailable && !replacement_arrives {
                let deadline = std::time::Instant::now() + Duration::from_secs(30);
                while !publication.ownership_unrecoverable() {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "cleanup left the temporary source connected"
                    );
                    std::thread::sleep(Duration::from_millis(10));
                }
                while !matches!(
                    super::stable_offer::selection_is_empty(&executor.seat),
                    Ok(true)
                ) {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "the compositor retained the temporary selection"
                    );
                    std::thread::sleep(Duration::from_millis(10));
                }
            }

            let authority = test_batch::begin(&mut controller, session);
            let next = authority.session().owner();
            if !probe_unavailable || replacement_arrives {
                let outcome = executor.execute(&read, authority.cancellation()).unwrap();
                let Some(ActionOutput::Clipboard { data_base64, .. }) = outcome.output else {
                    panic!("the prior selection should be restored");
                };
                let expected = if replacement_arrives {
                    "bmV3IG9mZmVy"
                } else {
                    "cHJpb3I="
                };
                assert_eq!(data_base64, expected);
            }
            executor.execute(&write, authority.cancellation()).unwrap();
            controller.finish_execution(next, Duration::ZERO);
            let cleanup = controller.begin_session_cleanup(session, next).unwrap();
            assert_eq!(executor.release_all(), None);
            controller.end_lease(cleanup);
        }
        assert_eq!(desktop.end(), None);
    }

    #[test]
    #[ignore = "requires Niri, Xvfb, AT-SPI and a systemd user manager"]
    fn a_temporary_worker_records_its_exit() {
        let root = super::desktop_directory::DesktopDirectory::new();
        let desktop =
            PrivateDesktop::start(&DesktopSpec::in_directory(root.desktop_path())).unwrap();
        let executor = ClipboardExecutor::initialise(desktop.endpoints()).unwrap();
        let cancellation = &test_batch::token();
        let mut snapshot = executor.snapshot_for_paste(cancellation).unwrap();
        executor
            .offer_paste_text("temporary", &mut snapshot, cancellation)
            .unwrap();
        let publication = snapshot.publication.as_ref().unwrap().as_ref().unwrap();
        assert!(!publication.ownership_unrecoverable());
        publication.withdraw_temporary().unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while !publication.ownership_unrecoverable() {
            assert!(
                std::time::Instant::now() < deadline,
                "the temporary worker did not report its exit"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        executor.restore_paste(snapshot, cancellation).unwrap_err();
        assert!(executor.release_all().unwrap().contains("worker ended"));
        assert!(executor.ensure_mutation_allowed().is_ok());
        assert_eq!(desktop.end(), None);
    }

    fn read_clipboard(
        executor: &ClipboardExecutor,
        mime_type: &str,
        cancellation: &waldo_controller::ExecutionToken,
    ) -> Vec<u8> {
        let result = executor
            .execute(
                &Action::ClipboardRead {
                    mime_type: mime_type.into(),
                },
                cancellation,
            )
            .unwrap();
        let Some(ActionOutput::Clipboard {
            mime_type: offered,
            data_base64,
            ..
        }) = result.output
        else {
            panic!("a read of {mime_type} must return clipboard bytes");
        };
        assert_eq!(offered, mime_type, "the type the clipboard offered");
        BASE64.decode(data_base64).unwrap()
    }

    /// Under each binding the compositor offers, a write offers every type
    /// it was given, and a restore and a paste each give back what they
    /// found.
    #[test]
    #[ignore = "requires Niri, Xvfb, AT-SPI and a systemd user manager"]
    fn each_binding_writes_every_type_and_gives_back_what_it_found() {
        use std::sync::atomic::Ordering::Acquire;

        let root = super::desktop_directory::DesktopDirectory::new();
        let desktop =
            PrivateDesktop::start(&DesktopSpec::in_directory(root.desktop_path())).unwrap();
        let html = "text/html";
        let plain = "text/plain;charset=utf-8";

        for wlr in [false, true] {
            let binding = if wlr { "wlr" } else { "ext" };
            if wlr {
                super::stable_offer::bind_wlr_on(desktop.endpoints());
            }
            // Each step that changes the clipboard binds the protocol under
            // test on a connection of its own.
            let binds_wlr = |step: &str, change: &mut dyn FnMut()| {
                let before = super::stable_offer::WLR_BINDS.load(Acquire);
                change();
                assert_eq!(
                    super::stable_offer::WLR_BINDS.load(Acquire) > before,
                    wlr,
                    "{step} under {binding} bound the wrong protocol"
                );
            };
            let executor = ClipboardExecutor::initialise(desktop.endpoints()).unwrap();
            let cancellation = &test_batch::token();
            let offer = Action::ClipboardWriteOffer {
                representations: vec![
                    ClipboardRepresentation {
                        mime_type: html.into(),
                        data_base64: BASE64.encode(format!("<b>{binding}</b>")),
                    },
                    ClipboardRepresentation {
                        mime_type: plain.into(),
                        data_base64: BASE64.encode(binding),
                    },
                ],
            };
            let offered = |executor: &ClipboardExecutor| {
                assert_eq!(
                    read_clipboard(executor, html, cancellation),
                    format!("<b>{binding}</b>").as_bytes(),
                    "{binding}"
                );
                assert_eq!(
                    read_clipboard(executor, plain, cancellation),
                    binding.as_bytes(),
                    "{binding}"
                );
            };

            binds_wlr("the write", &mut || {
                executor.execute(&offer, cancellation).unwrap();
            });
            offered(&executor);

            let preserved = executor
                .execute(&Action::ClipboardPreserve {}, cancellation)
                .unwrap();
            let Some(ActionOutput::ClipboardPreservation { preservation_id }) = preserved.output
            else {
                panic!("a preserve must return its guard's number");
            };
            executor
                .execute(
                    &Action::ClipboardWrite {
                        mime_type: plain.into(),
                        data_base64: BASE64.encode("replacement"),
                    },
                    cancellation,
                )
                .unwrap();
            assert_eq!(
                read_clipboard(&executor, plain, cancellation),
                b"replacement"
            );
            binds_wlr("the guard's restore", &mut || {
                executor
                    .execute(&Action::ClipboardRestore { preservation_id }, cancellation)
                    .unwrap();
            });
            offered(&executor);

            let mut snapshot = executor.snapshot_for_paste(cancellation).unwrap();
            binds_wlr("the paste's offer", &mut || {
                executor
                    .offer_paste_text("temporary", &mut snapshot, cancellation)
                    .unwrap();
            });
            assert_eq!(read_clipboard(&executor, plain, cancellation), b"temporary");
            let mut snapshot = Some(snapshot);
            binds_wlr("the paste's restore", &mut || {
                executor
                    .restore_paste(snapshot.take().unwrap(), cancellation)
                    .unwrap();
            });
            offered(&executor);
        }
        assert_eq!(desktop.end(), None);
    }

    #[test]
    fn oversized_temporary_text_is_refused_before_publication() {
        let executor = unused_seat_executor();
        // A snapshot with no selection left: a paste that went on past the
        // size check would fail on it, or on the unreachable seat, instead.
        let mut snapshot = super::PasteSnapshot {
            contents: ClipboardSnapshot {
                seat: executor.seat.clone(),
                sources: Vec::new(),
            },
            selection: None,
            publication: None,
        };
        let text = "x".repeat(super::MAX_CLIPBOARD_BYTES / super::TEXT_MIME_TYPES.len() + 1);
        let token = test_batch::token();
        let failure = executor
            .offer_paste_text(&text, &mut snapshot, &token)
            .unwrap_err();
        let ActionExecutionFailure::NotExecuted { error } = failure else {
            panic!("an oversized paste is refused before it acts: {failure:?}");
        };
        assert!(snapshot.publication.is_none());
        assert_eq!(error.code, ErrorCode::UnsupportedCapability);
        assert!(
            error.message.contains("byte transfer limit"),
            "{}",
            error.message
        );
    }

    #[test]
    fn text_reads_decode_supported_encodings_without_loss() {
        for (mime, bytes, expected) in [
            ("text/plain", "Waldo λ".as_bytes(), Some("Waldo λ")),
            (
                "TEXT/HTML; Charset=\"UTF-8\"",
                b"<b>Waldo</b>",
                Some("<b>Waldo</b>"),
            ),
            (
                r#"text/plain; other="a; charset=latin1"; charset=utf-8"#,
                "λ".as_bytes(),
                Some("λ"),
            ),
            ("text/plain;charset=us-ascii", b"", Some("")),
            ("text/plain;charset=us-ascii", b"\xe9", None),
            ("text/plain;charset=ISO-8859-1", b"caf\xe9", Some("café")),
            ("TEXT", "café".as_bytes(), Some("café")),
            ("UTF8_STRING", "λ".as_bytes(), Some("λ")),
            ("STRING", b"caf\xe9", Some("café")),
            ("text/plain;charset=shift_jis", b"plain ASCII", None),
            ("text/plain;charset=utf-8", b"\xff", None),
            ("application/octet-stream", b"plain ASCII", None),
        ] {
            assert_eq!(
                super::clipboard_text(mime, bytes).as_deref(),
                expected,
                "{mime}"
            );
        }
    }

    #[test]
    fn clipboard_text_is_omitted_when_json_expansion_exceeds_its_budget() {
        let data = vec![0; super::MAX_CLIPBOARD_BYTES / 6 + 1];
        assert_eq!(super::clipboard_text("text/plain", &data), None);
    }

    #[test]
    fn string_offers_have_latin1_bytes_and_utf8_aliases_keep_utf8() {
        for text in ["é", "λ"] {
            let representations = super::temporary_text_representations(text).unwrap();
            let string = representations.iter().find(|(mime, _)| mime == "STRING");
            if text == "é" {
                assert_eq!(
                    string.expect("Latin-1 text must offer STRING").1,
                    vec![0xe9]
                );
            } else {
                assert!(string.is_none(), "non-Latin-1 text must not offer STRING");
            }
            for mime in super::TEXT_MIME_TYPES
                .iter()
                .filter(|mime| **mime != "STRING")
            {
                let (_, bytes) = representations
                    .iter()
                    .find(|(name, _)| name == mime)
                    .expect("every UTF-8 alias must be offered");
                assert_eq!(bytes, text.as_bytes(), "{mime}");
            }
        }
    }

    #[test]
    fn poisoned_preservation_reports_a_limitation_and_keeps_mutation_blocked() {
        let executor = unused_seat_executor();
        poison_preservation(&executor);
        let limitation = executor
            .limitation()
            .expect("poisoned state must be disclosed");
        assert!(
            limitation.contains("poisoned") && limitation.contains("restarts"),
            "{limitation}"
        );
        assert!(executor.ensure_mutation_allowed().is_err());
    }

    #[test]
    fn failed_restoration_is_retained_even_under_a_poisoned_lock() {
        let executor = unused_seat_executor();
        poison_preservation(&executor);
        let snapshot = ClipboardSnapshot {
            seat: executor.seat.clone(),
            sources: vec![("text/plain".into(), b"private saved bytes".to_vec())],
        };
        let error = executor.restore_temporary(snapshot.clone()).unwrap_err();
        let limitation = executor
            .limitation()
            .expect("recorded failure must be reported");
        assert!(limitation.contains(&error.message), "{limitation}");
        assert!(!limitation.contains("private saved bytes"));
        let state = executor.preservation.lock().unwrap_err().into_inner();
        assert_eq!(state.failure.as_ref(), Some(&error));
        assert_eq!(
            state.fallback_restore.as_ref().unwrap().sources,
            snapshot.sources
        );
    }

    #[test]
    #[ignore = "requires a live Wayland data-control session"]
    fn live_snapshot_returns_within_its_hard_deadline() {
        let executor = ClipboardExecutor::initialise(&live_endpoints()).unwrap();
        // The deadline is five seconds; a busy machine may add to it.
        let started = Instant::now();
        let _ = executor.snapshot();
        assert!(started.elapsed() < Duration::from_secs(30));
    }

    /// A GTK application on `desktop` that offers `text` on the clipboard
    /// under `mime` alone, returned once the offer is made.
    fn gtk_owner(desktop: &PrivateDesktop, mime: &str, text: &str) -> std::process::Child {
        let ready = desktop.directory().join("gtk-offer-ready");
        let environment = desktop.launch_environment();
        let mut builder = Command::new("python3");
        for name in environment.unset {
            builder.env_remove(name);
        }
        let mut child = builder
            .envs(environment.set)
            .env("GDK_BACKEND", "wayland")
            .args(["-c", include_str!("../tests/fixtures/gtk_offer.py")])
            .arg(&ready)
            .args([mime, text])
            .spawn()
            .unwrap();
        if let Err(error) = desktop.adopt_launched(child.id()) {
            let _ = child.kill();
            let _ = child.wait();
            panic!("adopt the GTK clipboard owner: {error}");
        }

        let ready_deadline = Instant::now() + Duration::from_secs(30);
        while !ready.exists() {
            assert!(
                Instant::now() < ready_deadline && child.try_wait().unwrap().is_none(),
                "GTK clipboard fixture did not publish its offer"
            );
            thread::sleep(Duration::from_millis(10));
        }
        child
    }

    #[test]
    #[ignore = "requires Niri, Xvfb, AT-SPI, GTK 4 PyGObject and a systemd user manager"]
    fn snapshot_reads_a_gtk_offer_within_its_deadline() {
        let root = super::desktop_directory::DesktopDirectory::new();
        let desktop =
            PrivateDesktop::start(&DesktopSpec::in_directory(root.desktop_path())).unwrap();
        let executor = ClipboardExecutor::initialise(desktop.endpoints()).unwrap();
        let mime = "text/plain;charset=utf-8";
        let text = "Waldo snapshot λ";
        let mut child = gtk_owner(&desktop, mime, text);

        let (answer, snapshot) = std::sync::mpsc::sync_channel(1);
        thread::spawn(move || {
            let _ = answer.send(executor.snapshot());
        });
        let snapshot = snapshot.recv_timeout(Duration::from_secs(30));
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(desktop.end(), None);

        assert_eq!(
            snapshot
                .expect("GTK clipboard snapshot did not return")
                .unwrap()
                .sources,
            [(mime.into(), text.as_bytes().to_vec())]
        );
    }

    #[test]
    #[ignore = "requires Niri, Xvfb, AT-SPI, GTK 4 PyGObject and a systemd user manager"]
    fn a_plain_text_read_is_answered_from_a_gtk_offer_that_names_utf8() {
        let root = super::desktop_directory::DesktopDirectory::new();
        let desktop =
            PrivateDesktop::start(&DesktopSpec::in_directory(root.desktop_path())).unwrap();
        let executor = ClipboardExecutor::initialise(desktop.endpoints()).unwrap();
        let offered = "text/plain;charset=utf-8";
        let text = "Waldo read λ";
        let mut child = gtk_owner(&desktop, offered, text);

        let token = test_batch::token();
        let read = |mime_type: &str| {
            executor.execute(
                &Action::ClipboardRead {
                    mime_type: mime_type.into(),
                },
                &token,
            )
        };
        let plain = read("text/plain");
        let other = read("text/html");
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(desktop.end(), None);

        assert_eq!(
            plain.unwrap().output,
            Some(ActionOutput::Clipboard {
                mime_type: offered.into(),
                data_base64: BASE64.encode(text),
                text: Some(text.into()),
            })
        );
        let refusal = other.unwrap_err();
        assert!(
            matches!(refusal, ActionExecutionFailure::NotExecuted { .. }),
            "{refusal:?}"
        );
        assert_eq!(
            refusal.error().message,
            r#"the clipboard does not offer "text/html"; it offers "text/plain;charset=utf-8""#
        );
    }

    #[test]
    #[ignore = "requires an empty live Wayland clipboard and temporarily owns it"]
    fn live_ordered_publication_advertises_and_restores_one_exact_generation() {
        let executor = ClipboardExecutor::initialise(&live_endpoints()).unwrap();
        let original = executor.snapshot().unwrap();
        assert!(
            original.sources.is_empty(),
            "the ordered-publication test requires an empty clipboard"
        );
        let expected = vec![
            ("application/x-waldo-first".into(), b"first".to_vec()),
            ("application/x-waldo-second".into(), b"second".to_vec()),
        ];

        let proof = (|| {
            super::stable_offer::publish(&executor.seat, expected.clone())?;
            super::stable_offer::snapshot(&executor.seat, 1024)
        })();
        let cleared = ClipboardExecutor::restore_snapshot(&original);

        cleared.expect("clear the test offer after the live ordered-offer proof");
        assert_eq!(proof.unwrap(), expected);
    }

    #[test]
    fn mime_types_fail_closed_before_wayland_dispatch() {
        assert_eq!(
            validate_mime_type("").unwrap_err().code,
            ErrorCode::InvalidRequest
        );
        assert_eq!(
            validate_mime_type("text/plain\0hidden").unwrap_err().code,
            ErrorCode::InvalidRequest
        );
        assert!(validate_mime_type("text/plain;charset=utf-8").is_ok());
    }

    #[test]
    fn atomic_offer_validation_preserves_order_and_exact_bytes() {
        let representations = [
            representation("text/html", b"<b>html</b>"),
            representation("text/plain", b"plain"),
        ];

        assert_eq!(
            decode_offer(&representations, 1024).unwrap(),
            [
                ("text/html".into(), b"<b>html</b>".to_vec()),
                ("text/plain".into(), b"plain".to_vec()),
            ]
        );
    }

    #[test]
    fn atomic_offer_validation_rejects_the_complete_invalid_set_before_dispatch() {
        assert_eq!(
            decode_offer(&[], 1024).unwrap_err().code,
            ErrorCode::InvalidRequest
        );
        assert_eq!(
            decode_offer(
                &[
                    representation("text/plain", b"one"),
                    representation("text/plain", b"two"),
                ],
                1024,
            )
            .unwrap_err()
            .code,
            ErrorCode::InvalidRequest
        );
        assert_eq!(
            decode_offer(
                &[
                    representation("text/plain", b"one"),
                    ClipboardRepresentation {
                        mime_type: "text/html".into(),
                        data_base64: "not base64".into(),
                    },
                ],
                1024,
            )
            .unwrap_err()
            .code,
            ErrorCode::InvalidRequest
        );
        assert_eq!(
            decode_offer(
                &[
                    representation("text/html", b"1234"),
                    representation("text/plain", b"56"),
                ],
                5,
            )
            .unwrap_err()
            .code,
            ErrorCode::InvalidRequest
        );
    }

    #[test]
    fn a_single_type_write_is_held_to_the_offers_rules() {
        let write = |mime_type: &str, data_base64: String| Action::ClipboardWrite {
            mime_type: mime_type.into(),
            data_base64,
        };
        assert_eq!(
            super::written_representations(&write("text/plain", BASE64.encode("one"))),
            Some(vec![("text/plain", "b25l")])
        );
        for refused in [
            write("", BASE64.encode("one")),
            write("text/plain", "not base64".into()),
            write(
                "text/plain",
                BASE64.encode(vec![0; super::MAX_CLIPBOARD_BYTES + 1]),
            ),
        ] {
            assert_eq!(
                super::validate_action_shape(&refused).unwrap_err().code,
                ErrorCode::InvalidRequest,
                "{refused:?}"
            );
        }
        assert!(
            super::validate_action_shape(&write(
                "text/plain",
                BASE64.encode(vec![0; super::MAX_CLIPBOARD_BYTES])
            ))
            .is_ok()
        );
    }

    #[test]
    fn cleanup_failure_retains_the_guard_blocks_mutation_and_surfaces_a_limitation() {
        let executor = guarded_executor(ConnectionId::new(1), DrivingSessionId::new(1));
        let failure = executor
            .cleanup_with(|_| {
                Err(ProtocolError::backend_failure(
                    "deliberate restoration acknowledgement loss",
                    true,
                ))
            })
            .unwrap_err();
        assert!(matches!(
            failure, super::CleanupFailure::Restoration(error)
                if error.message.contains("acknowledgement loss")
        ));

        assert!(executor.ensure_mutation_allowed().is_err());
        let limitation = executor.limitation().unwrap();
        assert!(limitation.contains("exact restoration"));
        assert!(!limitation.contains("payload"));
        assert!(executor.preservation.lock().unwrap().guard.is_some());

        executor.cleanup_with(|_| Ok(None)).unwrap();
        assert!(executor.ensure_mutation_allowed().is_ok());
        assert!(executor.limitation().is_none());
        assert!(executor.preservation.lock().unwrap().guard.is_none());
    }

    /// The seat reaches no compositor, so each attempt to put the clipboard
    /// back fails as it would on one that has stopped answering.
    #[test]
    fn a_guard_its_lease_could_not_restore_does_not_refuse_the_next_lease() {
        let mut controller = test_batch::controller();
        let desktop = controller.live_desktop();
        let authority = test_batch::begin(&mut controller, desktop);
        let owner = authority.session().owner();
        let executor = guarded_executor(owner, authority.session().id());
        controller.finish_execution(owner, Duration::ZERO);

        // While the lease lasts, as after a refused handover, the guard is
        // kept to be tried again and writes are refused.
        for _ in 0..2 {
            let report = executor.release_for_lease_end();
            assert_eq!(report.clipboard, None);
            let limitation = report.clipboard_restore.unwrap();
            assert!(limitation.contains("could not be put back"), "{limitation}");
            assert!(limitation.contains("connect to Wayland"), "{limitation}");
            assert!(!limitation.contains("not retained evidence"));
            assert!(executor.preservation.lock().unwrap().guard.is_some());
            assert!(executor.ensure_mutation_allowed().is_err());
        }

        let cleanup = controller.begin_session_cleanup(desktop, owner).unwrap();
        controller.end_lease(cleanup);
        executor.forget_ended_lease();

        assert_eq!(executor.limitation(), None);
        let next = test_batch::begin(&mut controller, desktop);
        for action in [
            Action::ClipboardPreserve {},
            Action::ClipboardWrite {
                mime_type: "text/plain".into(),
                data_base64: BASE64.encode("next lease"),
            },
        ] {
            let failure = executor.execute(&action, next.cancellation()).unwrap_err();
            // The request passed the preservation checks and got as far as
            // the compositor that is not there.
            assert!(
                failure.error().message.contains("connect to Wayland"),
                "{action:?}: {failure:?}"
            );
        }
        executor
            .cleanup_with(|_| panic!("a later lease must not put back an earlier one's clipboard"))
            .unwrap();
    }

    #[test]
    fn a_clipboard_put_back_by_an_ended_lease_refuses_nothing_when_its_offer_fails() {
        let executor = guarded_executor(ConnectionId::new(1), DrivingSessionId::new(1));
        executor.cleanup_with(|_| Ok(None)).unwrap();
        {
            // What a restoration that published an offer leaves.
            let mut state = executor.preservation.lock().unwrap();
            state.published_restore = Some(ClipboardSnapshot {
                seat: executor.seat.clone(),
                sources: vec![("text/plain".into(), b"put back".to_vec())],
            });
            state.publication = Some(super::stable_offer::Publication::failed(
                ProtocolError::backend_failure("ordered publication connection closed", true),
            ));
        }
        executor.forget_ended_lease();

        assert!(executor.ensure_mutation_allowed().is_ok());
        assert_eq!(executor.limitation(), None);
        let caveat = executor.publication_caveat().unwrap();
        assert!(caveat.contains("connection closed"), "{caveat}");
        executor
            .cleanup_with(|_| panic!("a later lease must not put back an earlier one's clipboard"))
            .unwrap();
    }

    #[test]
    fn an_ordinary_write_that_stops_being_served_is_reported_without_blocking() {
        let executor = guarded_executor(ConnectionId::new(1), DrivingSessionId::new(1));
        {
            let mut state = executor.preservation.lock().unwrap();
            state.guard = None;
            state.publication = Some(super::stable_offer::Publication::failed(
                ProtocolError::backend_failure("consumer descriptor rejected the write", true),
            ));
        }

        assert!(executor.ensure_mutation_allowed().is_ok());
        assert!(executor.limitation().is_none());
        let caveat = executor.publication_caveat().unwrap();
        assert!(caveat.contains("no longer offered"), "{caveat}");
        assert!(
            caveat.contains("next clipboard write replaces it"),
            "{caveat}"
        );

        executor.replace_publication(None, None).unwrap();
        assert!(executor.publication_caveat().is_none());
    }

    #[test]
    fn background_publication_failure_promotes_the_private_restore_fallback() {
        let executor = guarded_executor(ConnectionId::new(1), DrivingSessionId::new(1));
        let snapshot = {
            let mut state = executor.preservation.lock().unwrap();
            let snapshot = state.guard.take().unwrap().snapshot;
            state.published_restore = Some(snapshot.clone());
            state.publication = Some(super::stable_offer::Publication::failed(
                ProtocolError::backend_failure("ordered publication connection closed", true),
            ));
            snapshot
        };

        assert!(executor.ensure_mutation_allowed().is_err());
        let limitation = executor.limitation().unwrap();
        assert!(limitation.contains("exact restoration"));
        assert!(!limitation.contains("not retained evidence"));

        let state = executor.preservation.lock().unwrap();
        assert!(state.failure.is_some());
        assert!(state.published_restore.is_none());
        assert_eq!(
            state.fallback_restore.as_ref().unwrap().sources,
            snapshot.sources
        );
    }

    #[test]
    fn cleanup_promotes_background_failure_before_retrying_the_private_restore() {
        let executor = guarded_executor(ConnectionId::new(1), DrivingSessionId::new(1));
        let expected = {
            let mut state = executor.preservation.lock().unwrap();
            let snapshot = state.guard.take().unwrap().snapshot;
            state.published_restore = Some(snapshot.clone());
            state.publication = Some(super::stable_offer::Publication::failed(
                ProtocolError::backend_failure("ordered publication connection closed", true),
            ));
            snapshot.sources
        };

        executor
            .cleanup_with(|snapshot| {
                assert_eq!(snapshot.sources, expected);
                Ok(None)
            })
            .unwrap();

        let state = executor.preservation.lock().unwrap();
        assert!(state.failure.is_none());
        assert!(state.fallback_restore.is_none());
        assert!(state.published_restore.is_none());
    }

    #[test]
    fn a_live_guard_refuses_a_second_guard_before_wayland_access() {
        let executor = guarded_executor(ConnectionId::new(1), DrivingSessionId::new(1));
        let token = test_batch::token();

        let result = executor.execute(&Action::ClipboardPreserve {}, &token);

        assert!(matches!(
            result,
            Err(ActionExecutionFailure::NotExecuted { error })
                if error.code == ErrorCode::InvalidRequest
        ));
    }

    /// Each of a guard's number, owner and driving session alone refuses
    /// a restore or a keep that differs from it, and leaves the guard live.
    #[test]
    fn restoring_and_keeping_are_refused_where_one_of_number_owner_and_session_differs() {
        let cancellation = &test_batch::token();
        let caller_owner = cancellation.owner();
        let caller_session = cancellation.driving_session();
        let other_owner = ConnectionId::new(caller_owner.get() + 1);
        let other_session = DrivingSessionId::new(caller_session.get() + 1);
        let guard_number = ClipboardPreservationId::new(1);
        let other_number = ClipboardPreservationId::new(2);

        for (difference, guard_owner, guard_session, asked_number, refusal, says) in [
            (
                "number",
                caller_owner,
                caller_session,
                other_number,
                ErrorCode::InvalidRequest,
                "the guard this driving session holds is 1",
            ),
            (
                "owner",
                other_owner,
                caller_session,
                guard_number,
                ErrorCode::NotLeaseOwner,
                "another driving session",
            ),
            (
                "session",
                caller_owner,
                other_session,
                guard_number,
                ErrorCode::NotLeaseOwner,
                "another driving session",
            ),
        ] {
            let executor = guarded_executor(guard_owner, guard_session);
            for action in [
                Action::ClipboardRestore {
                    preservation_id: asked_number,
                },
                Action::ClipboardKeep {
                    preservation_id: asked_number,
                },
            ] {
                let result = executor.execute(&action, cancellation);
                assert!(
                    matches!(
                        &result,
                        Err(ActionExecutionFailure::NotExecuted { error })
                            if error.code == refusal && error.message.contains(says)
                    ),
                    "{action:?} with a differing {difference}: {result:?}"
                );
                assert!(
                    executor.preservation.lock().unwrap().guard.is_some(),
                    "{action:?} with a differing {difference} consumed the guard"
                );
            }
        }
    }

    #[test]
    fn keep_consumes_the_guard_without_restoring_and_consumed_actions_fail_closed() {
        let executor = guarded_executor(ConnectionId::new(1), DrivingSessionId::new(1));
        let token = test_batch::token();
        let keep = Action::ClipboardKeep {
            preservation_id: ClipboardPreservationId::new(1),
        };

        executor.execute(&keep, &token).unwrap();
        executor
            .cleanup_with(|_| panic!("a kept clipboard must not be restored at cleanup"))
            .unwrap();

        assert!(matches!(
            executor.execute(&keep, &token),
            Err(ActionExecutionFailure::NotExecuted { error })
                if error.code == ErrorCode::InvalidRequest
        ));
        assert!(matches!(
            executor.restore_guard_with(
                ClipboardPreservationId::new(1),
                &token,
                |_| panic!("a consumed guard must fail before restoration"),
            ),
            Err(ActionExecutionFailure::NotExecuted { error })
                if error.code == ErrorCode::InvalidRequest
        ));
    }

    #[test]
    fn restore_consumes_the_guard_and_consumed_actions_fail_closed() {
        let executor = guarded_executor(ConnectionId::new(1), DrivingSessionId::new(1));
        let token = test_batch::token();

        executor
            .restore_guard_with(ClipboardPreservationId::new(1), &token, |_| Ok(None))
            .unwrap();

        assert!(matches!(
            executor.execute(
                &Action::ClipboardKeep {
                    preservation_id: ClipboardPreservationId::new(1),
                },
                &token,
            ),
            Err(ActionExecutionFailure::NotExecuted { error })
                if error.code == ErrorCode::InvalidRequest
        ));
        assert!(matches!(
            executor.restore_guard_with(
                ClipboardPreservationId::new(1),
                &token,
                |_| panic!("a consumed guard must fail before restoration"),
            ),
            Err(ActionExecutionFailure::NotExecuted { error })
                if error.code == ErrorCode::InvalidRequest
        ));
    }

    #[test]
    fn a_restored_guard_leaves_no_limitation_for_a_paste_that_failed_to_restore() {
        // What the restoration publishes: nothing for a clipboard that was
        // empty, an offer for one that held something.
        restore_guard_after_a_failed_paste(None);
        restore_guard_after_a_failed_paste(Some(
            super::stable_offer::Publication::replaced_for_test(),
        ));
    }

    fn restore_guard_after_a_failed_paste(restored: Option<super::stable_offer::Publication>) {
        let executor = guarded_executor(ConnectionId::new(1), DrivingSessionId::new(1));
        let token = test_batch::token();
        {
            let mut state = executor.preservation.lock().unwrap();
            state.pending_paste_restore = Some(super::PendingPasteRestore {
                snapshot: ClipboardSnapshot {
                    seat: executor.seat.clone(),
                    sources: vec![("text/plain".into(), b"before the paste".to_vec())],
                },
                owner: Ok(super::stable_offer::Publication::replaced_for_test()),
            });
            ClipboardExecutor::restore_pending_paste(&mut state, Some(&token), |_, _, _, _| {
                Err((
                    ProtocolError::backend_failure("paste restoration failed", true),
                    true,
                ))
            })
            .unwrap_err();
        }
        assert!(executor.limitation().is_some());

        executor
            .restore_guard_with(ClipboardPreservationId::new(1), &token, |_| Ok(restored))
            .unwrap();

        assert_eq!(executor.limitation(), None);
        assert_eq!(executor.release_all(), None);
        assert!(executor.ensure_mutation_allowed().is_ok());
    }

    fn decode_offer(
        representations: &[ClipboardRepresentation],
        max_bytes: usize,
    ) -> Result<Vec<(String, Vec<u8>)>, ProtocolError> {
        let offer = Action::ClipboardWriteOffer {
            representations: representations.to_vec(),
        };
        decode_representations(super::written_representations(&offer).unwrap(), max_bytes)
    }

    fn representation(mime_type: &str, data: &[u8]) -> ClipboardRepresentation {
        ClipboardRepresentation {
            mime_type: mime_type.into(),
            data_base64: BASE64.encode(data),
        }
    }

    fn guarded_executor(owner: ConnectionId, session: DrivingSessionId) -> ClipboardExecutor {
        ClipboardExecutor {
            seat: unreachable_seat("seat0"),
            preservation: Arc::new(Mutex::new(PreservationState {
                next_id: 1,
                guard: Some(PreservationGuard {
                    id: ClipboardPreservationId::new(1),
                    owner,
                    session,
                    snapshot: ClipboardSnapshot {
                        seat: unreachable_seat("seat0"),
                        sources: vec![("text/plain".into(), b"not retained evidence".to_vec())],
                    },
                }),
                fallback_restore: None,
                pending_paste_restore: None,
                published_restore: None,
                publication: None,
                failure: None,
                publication_failure: None,
            })),
        }
    }
}
