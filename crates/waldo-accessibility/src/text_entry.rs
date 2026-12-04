//! Text entered by the semantic route: the edit a paste or the keyboard
//! makes, at the caret or in place of the selection, read back where the
//! field gives its text.

use std::time::Duration;

use atspi_common::{Interface, InterfaceSet};
use zbus::{Connection, Proxy};

use waldo_action::{ActionExecution, ActionExecutionFailure};
use waldo_controller::ExecutionToken;
use waldo_protocol::{ActionRoute, ElementHandle, ErrorCode, ProtocolError};

use super::{
    ACCESSIBLE, AccessibilityBackend, EDITABLE_TEXT, ObservedElement, TEXT,
    focused_field::{
        FieldPlace, PlaceUnread, edited_value, read_place, read_range, require_focus, text_proxy,
    },
    stale_target,
};

/// How long the field may take to answer the reads that place the entry.
const PLACE_TIMEOUT: Duration = Duration::from_millis(500);
/// How long the edit may take to be dispatched.
const DISPATCH_TIMEOUT: Duration = Duration::from_secs(1);
/// How long the field may take to show the entered text.
const READBACK_DEADLINE: Duration = Duration::from_secs(1);

/// Refuses text the semantic route cannot enter exactly. Toolkits disagree
/// on whether AT-SPI InsertText's length counts bytes, UTF-16 units or
/// characters, so only ASCII text, where the three agree, is inserted.
/// Setting the whole value the edit should leave is no substitute: a field
/// that limits its length truncates that value from the end, deleting text
/// the edit was to keep.
fn require_ascii(text: &str) -> Result<(), ProtocolError> {
    if text.is_ascii() {
        Ok(())
    } else {
        Err(ProtocolError::unsupported_capability(
            "the semantic route enters only ASCII text, since toolkits count the length of other text differently",
        ))
    }
}

impl AccessibilityBackend {
    /// Enters `text` into `element`, the element found with focus, as a
    /// paste or the keyboard would: at its caret, or in place of its
    /// selection, leaving the rest of the field as it was, with the caret
    /// after the text. The field is read back for the text where it gives
    /// its text; otherwise the entry is receipted indeterminate.
    ///
    /// Text beyond ASCII is refused as unsupported before anything is read.
    /// Focus seen to have left the field, or its window, refuses the entry
    /// as a changed focus, and focus that cannot be read refuses it as a
    /// stale target, with nothing entered. A field that offers no place to
    /// edit refuses it as unsupported, which leaves another route free to
    /// try.
    pub async fn enter_focused_text(
        &self,
        element: &ElementHandle,
        text: &str,
        cancellation: &ExecutionToken,
        check_window: impl FnOnce() -> Result<(), ActionExecutionFailure>,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        require_ascii(text).map_err(ActionExecutionFailure::not_executed)?;
        let found = self.state.lock().ok().and_then(|state| {
            let element = state.registry.handles.get(element)?.clone();
            Some((state.connection.inner().clone(), element))
        });
        let (connection, element) = found.ok_or_else(|| {
            ActionExecutionFailure::not_executed(stale_target(
                "the focused accessibility element was retired",
            ))
        })?;
        let (editable, place) = prepare_edit(
            editable_proxy(&connection, &element),
            cancellation,
            check_window,
            || async {
                read_place(&connection, &element)
                    .await
                    .map_err(|unread| ActionExecutionFailure::not_executed(refusal(unread)))
            },
            || async {
                require_focus(&connection, &element)
                    .await
                    .map_err(|unread| ActionExecutionFailure::not_executed(refusal(unread)))
            },
        )
        .await?;
        tokio::time::timeout(
            DISPATCH_TIMEOUT,
            dispatch(&connection, &element, editable, &place, text),
        )
        .await
        .unwrap_or_else(|_| {
            Err(indeterminate(
                "the field did not answer the text entry in time",
            ))
        })?;
        match tokio::time::timeout(
            READBACK_DEADLINE,
            read_back(&connection, &element, &place, text),
        )
        .await
        {
            Ok(Ok(())) => Ok(ActionRoute::Accessibility.into()),
            Ok(Err(reason)) => Err(indeterminate(&format!(
                "the text was entered but could not be read back: {reason}"
            ))),
            Err(_) => Err(indeterminate(
                "the text was entered but the field did not show it, with the caret after it, before the deadline",
            )),
        }
    }
}

async fn prepare_edit<T, P>(
    preparing: impl Future<Output = Result<T, ActionExecutionFailure>>,
    cancellation: &ExecutionToken,
    check_window: impl FnOnce() -> Result<(), ActionExecutionFailure>,
    read_place: impl AsyncFnOnce() -> Result<P, ActionExecutionFailure>,
    check_field: impl AsyncFnOnce() -> Result<(), ActionExecutionFailure>,
) -> Result<(T, P), ActionExecutionFailure> {
    let timed_out = |_| ActionExecutionFailure::not_executed(refusal(PlaceUnread::FocusUnknown));
    let prepared = tokio::time::timeout(PLACE_TIMEOUT, preparing).await;
    refuse_cancelled(cancellation)?;
    let prepared = prepared.map_err(timed_out)??;
    let place = tokio::time::timeout(PLACE_TIMEOUT, read_place()).await;
    refuse_cancelled(cancellation)?;
    let place = place.map_err(timed_out)??;
    check_window()?;
    refuse_cancelled(cancellation)?;
    let focused = tokio::time::timeout(PLACE_TIMEOUT, check_field()).await;
    refuse_cancelled(cancellation)?;
    focused.map_err(timed_out)??;
    Ok((prepared, place))
}

fn refuse_cancelled(cancellation: &ExecutionToken) -> Result<(), ActionExecutionFailure> {
    if cancellation.is_cancelled() {
        return Err(ActionExecutionFailure::not_executed(
            ProtocolError::cancelled("text entry was cancelled before AT-SPI dispatch"),
        ));
    }
    Ok(())
}

fn refusal(unread: PlaceUnread) -> ProtocolError {
    match unread {
        PlaceUnread::FocusMoved(reason) => {
            ProtocolError::focus_changed(format!("{reason}; no text was entered"))
        }
        PlaceUnread::FocusUnknown => stale_target(
            "whether the focused field still had focus could not be read; no text was entered",
        ),
        PlaceUnread::NoPlace(reason) => ProtocolError::unsupported_capability(reason),
    }
}

fn indeterminate(message: &str) -> ActionExecutionFailure {
    ActionExecutionFailure::indeterminate(
        ActionRoute::Accessibility,
        ProtocolError {
            code: ErrorCode::VerificationFailed,
            message: message.to_owned(),
            retryable: false,
        },
    )
}

async fn editable_proxy<'a>(
    connection: &Connection,
    element: &'a ObservedElement,
) -> Result<Proxy<'a>, ActionExecutionFailure> {
    let unsupported = || {
        ActionExecutionFailure::not_executed(ProtocolError::unsupported_capability(
            "accessibility element does not expose editable text",
        ))
    };
    // A proxy is built without asking the object, so the interface is
    // checked first: a call on an absent interface would fail after the
    // fact as indeterminate, though nothing was entered.
    let accessible = text_proxy(connection, &element.key, ACCESSIBLE)
        .await
        .ok_or_else(unsupported)?;
    let interfaces: InterfaceSet =
        accessible
            .call("GetInterfaces", &())
            .await
            .map_err(|error| {
                ActionExecutionFailure::not_executed(ProtocolError::backend_failure(
                    format!("read accessibility interfaces before text entry: {error}"),
                    true,
                ))
            })?;
    if !interfaces.contains(Interface::EditableText) {
        return Err(unsupported());
    }
    text_proxy(connection, &element.key, EDITABLE_TEXT)
        .await
        .ok_or_else(unsupported)
}

/// A replacement deletes the selection before inserting. If insertion
/// fails after deletion, the field may have been left without the selection.
async fn dispatch(
    connection: &Connection,
    element: &ObservedElement,
    editable: Proxy<'_>,
    place: &FieldPlace,
    text: &str,
) -> Result<(), ActionExecutionFailure> {
    let length =
        i32::try_from(text.len()).map_err(|_| ActionExecutionFailure::not_executed(too_long()))?;
    let mut changed = false;
    if place.start < place.end {
        step(
            &mut changed,
            "DeleteText",
            editable.call("DeleteText", &(place.start, place.end)).await,
        )?;
    }
    step(
        &mut changed,
        "InsertText",
        editable
            .call("InsertText", &(place.start, text, length))
            .await,
    )?;
    // Toolkits differ on whether an insertion moves the caret; the keyboard
    // and a paste leave it after the text, so the next entry follows it.
    if let Some(caret) = text_proxy(connection, &element.key, TEXT).await {
        let after = place.start + text.chars().count() as i32;
        // The readback confirms where the caret ended, whatever this answers.
        let _: Result<bool, _> = caret.call("SetCaretOffset", &(after,)).await;
    }
    Ok(())
}

/// One call of an edit: a field that refuses the first leaves itself as it
/// was; a refusal or failure after the field changed leaves it unknown.
fn step(
    changed: &mut bool,
    method: &str,
    call: Result<bool, zbus::Error>,
) -> Result<(), ActionExecutionFailure> {
    match call {
        Ok(true) => {
            *changed = true;
            Ok(())
        }
        Ok(false) if !*changed => Err(ActionExecutionFailure::not_executed(
            ProtocolError::unsupported_capability(format!(
                "the focused field refused AT-SPI {method}"
            )),
        )),
        Ok(false) => Err(indeterminate(&format!(
            "the focused field refused AT-SPI {method} after its selection was deleted"
        ))),
        Err(error) if *changed => Err(indeterminate(&format!(
            "AT-SPI {method} failed after the selection was deleted: {error}"
        ))),
        Err(error) => Err(indeterminate(&format!("AT-SPI {method} failed: {error}"))),
    }
}

fn too_long() -> ProtocolError {
    ProtocolError::invalid_request("the text is too long for AT-SPI to enter")
}

/// Waits until the field holds what the edit leaves; otherwise says why it
/// cannot be read.
async fn read_back(
    connection: &Connection,
    element: &ObservedElement,
    place: &FieldPlace,
    text: &str,
) -> Result<(), &'static str> {
    if place.password
        && let Err(reason) = place.text
    {
        return Err(reason);
    }
    let field = text_proxy(connection, &element.key, TEXT)
        .await
        .ok_or(super::focused_field::UNREADABLE)?;
    let inserted = text.chars().count() as i32;
    let expected_count = place.characters - (place.end - place.start) + inserted;
    loop {
        if holds_edit(&field, place, text, inserted, expected_count).await? {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Whether the field now holds the edit: the whole value where it was read
/// whole, otherwise the text at its place and a length that says nothing
/// else was removed or added; and the caret after the text, where the next
/// entry goes.
async fn holds_edit(
    field: &Proxy<'_>,
    place: &FieldPlace,
    text: &str,
    inserted: i32,
    expected_count: i32,
) -> Result<bool, &'static str> {
    let count: i32 = field
        .get_property("CharacterCount")
        .await
        .map_err(|_| super::focused_field::UNREADABLE)?;
    if count != expected_count {
        return Ok(false);
    }
    let whole = place
        .text
        .as_deref()
        .ok()
        .and_then(|before| edited_value(before, place.start, place.end, text).ok());
    let text_held = match whole {
        Some(whole) => read_range(field, 0, count).await? == whole,
        None => read_range(field, place.start, place.start + inserted).await? == text,
    };
    let caret: i32 = field
        .get_property("CaretOffset")
        .await
        .map_err(|_| "the field's caret could not be read")?;
    Ok(text_held && caret == place.start + inserted)
}

#[cfg(test)]
mod tests {
    use waldo_protocol::ErrorCode;

    use super::{ActionExecutionFailure, prepare_edit, require_ascii};

    #[test]
    fn only_ascii_text_takes_the_semantic_route() {
        assert!(require_ascii("Waldo 42!").is_ok());
        assert_eq!(
            require_ascii("λ").unwrap_err().code,
            ErrorCode::UnsupportedCapability
        );
    }

    #[tokio::test]
    async fn focus_lost_while_reading_the_selection_refuses_the_edit() {
        use std::{cell::Cell, time::Duration};
        use waldo_controller::Controller;
        use waldo_protocol::ProtocolError;

        let mut controller = Controller::new(Duration::from_secs(30));
        let connection = controller.connect();
        let authority = controller
            .begin_execution(controller.live_desktop(), connection, Duration::ZERO)
            .unwrap();
        let focus = Cell::new(true);
        let failure = prepare_edit(
            async { Ok(()) },
            authority.cancellation(),
            || Ok(()),
            async || {
                focus.set(false);
                Ok(3..5)
            },
            async || {
                if focus.get() {
                    Ok(())
                } else {
                    Err(ActionExecutionFailure::not_executed(
                        ProtocolError::focus_changed("the field lost focus"),
                    ))
                }
            },
        )
        .await
        .unwrap_err();
        assert_eq!(failure.error().code, ErrorCode::FocusChanged);
    }

    #[tokio::test]
    async fn stop_during_the_field_or_window_check_leaves_no_prepared_edit() {
        use std::time::Duration;
        use waldo_controller::Controller;

        for stop_at in 0..4 {
            let mut controller = Controller::new(Duration::from_secs(30));
            let connection = controller.connect();
            let authority = controller
                .begin_execution(controller.live_desktop(), connection, Duration::ZERO)
                .unwrap();
            let cancellation = authority.cancellation();
            let failure = prepare_edit(
                async {
                    if stop_at == 0 {
                        cancellation.cancel();
                    }
                    Ok(())
                },
                cancellation,
                || {
                    assert!(stop_at >= 2);
                    if stop_at == 2 {
                        cancellation.cancel();
                    }
                    Ok(())
                },
                async || {
                    assert_ne!(stop_at, 0);
                    if stop_at == 1 {
                        cancellation.cancel();
                    }
                    Ok(())
                },
                async || {
                    assert_eq!(stop_at, 3);
                    cancellation.cancel();
                    Ok(())
                },
            )
            .await
            .unwrap_err();
            assert!(matches!(
                failure,
                ActionExecutionFailure::NotExecuted { .. }
            ));
            assert_eq!(failure.error().code, ErrorCode::Cancelled);
        }
    }
}
