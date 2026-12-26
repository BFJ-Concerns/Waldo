//! Text entered by the semantic route: the edit a paste or the keyboard
//! makes, at the caret or in place of the selection, read back where the
//! field gives its text.

use std::{task::Poll, time::Duration};

use atspi_common::{Interface, InterfaceSet};
use futures_lite::future;
use zbus::{Connection, Proxy};

use waldo_action::{ActionExecution, ActionExecutionFailure};
use waldo_controller::ExecutionToken;
use waldo_protocol::{ActionRoute, ElementHandle, ErrorCode, ProtocolError};

use super::{
    ACCESSIBLE, AccessibilityBackend, EDITABLE_TEXT, ObservedElement, TEXT,
    bus::{self, CALL_LIMIT, Unfinished},
    focused_field::{
        FieldPlace, MASKED, PlaceUnread, UNREADABLE, edited_value, holds_at, read_as_it_is,
        read_offsets, read_place, text_proxy,
    },
    patience::{Patience, SLOW_LIMIT},
    stale_target,
};

/// How long the field may take to show the entered text, with the caret after
/// it: as long as an application is given to answer one call, and longer where
/// it is slow to answer.
const READBACK_DEADLINE: Duration = CALL_LIMIT;
const READBACK_POLL: Duration = Duration::from_millis(20);
/// How often a Stop is looked for while the application has yet to answer.
const CANCELLATION_POLL: Duration = Duration::from_millis(20);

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
                    .and_then(|place| match place.embedded {
                        true => Err(PlaceUnread::NoPlace(EMBEDDED_PLACE)),
                        false => Ok(place),
                    })
                    .map_err(|unread| ActionExecutionFailure::not_executed(refusal(unread)))
            },
        )
        .await?;
        dispatch(&editable, &place, text, cancellation).await?;
        // A Stop gives up the wait, and with it a caret not yet moved.
        let shown = tokio::time::timeout(
            READBACK_DEADLINE + SLOW_LIMIT,
            unless_stopped(
                async { Ok(read_back(&connection, &element, &place, text).await) },
                cancellation,
            ),
        )
        .await;
        match shown {
            Ok(Err(_)) => Err(ActionExecutionFailure::indeterminate(
                ActionRoute::Accessibility,
                ProtocolError::cancelled(
                    "the text was entered, but the action batch was cancelled before the field was seen to show it, with the caret after it",
                ),
            )),
            // Its length, all that a password field shows, is no sign of what
            // was entered.
            _ if place.password => Err(indeterminate(&format!(
                "the text was entered but could not be read back: {}",
                MASKED
            ))),
            Ok(Ok(Ok(true))) => Ok(ActionRoute::Accessibility.into()),
            Ok(Ok(Err(reason))) => Err(indeterminate(&format!(
                "the text was entered but could not be read back: {reason}"
            ))),
            Ok(Ok(Ok(false))) | Err(_) => Err(indeterminate(
                "the text was entered but the field did not show it, with the caret after it, before the deadline",
            )),
        }
    }
}

const EMBEDDED_PLACE: &str = "the caret or the selection may be inside something embedded in the field's text, as a paragraph or a link is, where the accessibility route would replace the whole of it";

async fn prepare_edit<T, P>(
    preparing: impl Future<Output = Result<T, ActionExecutionFailure>>,
    cancellation: &ExecutionToken,
    check_window: impl FnOnce() -> Result<(), ActionExecutionFailure>,
    read_place: impl AsyncFnOnce() -> Result<P, ActionExecutionFailure>,
) -> Result<(T, P), ActionExecutionFailure> {
    let prepared = in_time(preparing, cancellation).await?;
    check_window()?;
    refuse_cancelled(cancellation)?;
    let place = in_time(read_place(), cancellation).await?;
    Ok((prepared, place))
}

/// What `reading` finds, unless the batch is stopped or the application is
/// too slow over it.
async fn in_time<T>(
    reading: impl Future<Output = Result<T, ActionExecutionFailure>>,
    cancellation: &ExecutionToken,
) -> Result<T, ActionExecutionFailure> {
    let read = tokio::time::timeout(
        SLOW_LIMIT,
        future::or(async { Some(reading.await) }, async {
            stopped(cancellation).await;
            None
        }),
    )
    .await;
    refuse_cancelled(cancellation)?;
    match read {
        Ok(Some(read)) => read,
        Ok(None) | Err(_) => Err(ActionExecutionFailure::not_executed(refusal(
            PlaceUnread::FocusUnknown,
        ))),
    }
}

/// Resolves once the batch is stopped.
async fn stopped(cancellation: &ExecutionToken) {
    while !cancellation.is_cancelled() {
        tokio::time::sleep(CANCELLATION_POLL).await;
    }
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

/// Sends the edit. A replacement deletes the selection before inserting. If
/// insertion fails after deletion, the field may have been left without the
/// selection. Each call has as long to be answered as any other on the bus,
/// and a Stop gives it up.
async fn dispatch(
    editable: &Proxy<'_>,
    place: &FieldPlace,
    text: &str,
    cancellation: &ExecutionToken,
) -> Result<(), ActionExecutionFailure> {
    let length =
        i32::try_from(text.len()).map_err(|_| ActionExecutionFailure::not_executed(too_long()))?;
    let mut changed = false;
    if place.start < place.end {
        let selection = (place.start, place.end);
        let deletion = editable.call("DeleteText", &selection);
        step(
            &mut changed,
            "DeleteText",
            unless_stopped(deletion, cancellation).await,
        )?;
    }
    let entry = (place.start, text, length);
    let insertion = editable.call("InsertText", &entry);
    step(
        &mut changed,
        "InsertText",
        unless_stopped(insertion, cancellation).await,
    )
}

/// What `call` answers, or that it was given up once the batch was stopped.
/// The Stop is looked for first, so that a call of several steps takes none
/// once it has been seen.
async fn unless_stopped<T>(
    call: impl Future<Output = zbus::Result<T>>,
    cancellation: &ExecutionToken,
) -> zbus::Result<T> {
    if cancellation.is_cancelled() {
        return Err(bus::abandoned(false));
    }
    let mut call = std::pin::pin!(call);
    let mut stopped = std::pin::pin!(stopped(cancellation));
    future::poll_fn(|context| {
        // Each time the call can go on, and not only as the poll comes round.
        if cancellation.is_cancelled() || stopped.as_mut().poll(context).is_ready() {
            return Poll::Ready(Err(bus::abandoned(true)));
        }
        call.as_mut().poll(context)
    })
    .await
}

/// One call of an edit: a field that refuses the first leaves itself as it
/// was; a refusal or failure after the field changed leaves it unknown.
fn step(
    changed: &mut bool,
    method: &str,
    call: Result<bool, zbus::Error>,
) -> Result<(), ActionExecutionFailure> {
    let after = if *changed {
        " after its selection was deleted"
    } else {
        ""
    };
    let error = match call {
        Ok(true) => {
            *changed = true;
            return Ok(());
        }
        Ok(false) if !*changed => {
            return Err(ActionExecutionFailure::not_executed(
                ProtocolError::unsupported_capability(format!(
                    "the focused field refused AT-SPI {method}"
                )),
            ));
        }
        Ok(false) => {
            return Err(indeterminate(&format!(
                "the focused field refused AT-SPI {method}{after}"
            )));
        }
        Err(error) => error,
    };
    Err(match bus::unfinished(&error) {
        Some(Unfinished::Abandoned { sent }) => {
            let stopped = ProtocolError::cancelled(format!(
                "the action batch was cancelled before the field answered AT-SPI {method}{after}"
            ));
            if sent || *changed {
                ActionExecutionFailure::indeterminate(ActionRoute::Accessibility, stopped)
            } else {
                ActionExecutionFailure::not_executed(stopped)
            }
        }
        Some(Unfinished::Unanswered) => indeterminate(&format!(
            "the field did not answer AT-SPI {method} in time{after}"
        )),
        None => indeterminate(&format!("AT-SPI {method} failed{after}: {error}")),
    })
}

fn too_long() -> ProtocolError {
    ProtocolError::invalid_request("the text is too long for AT-SPI to enter")
}

/// Waits until the field holds what the edit leaves, with the caret after
/// the text, where the next entry goes, and says whether it came to; otherwise
/// says why it cannot be read.
///
/// Toolkits differ on whether an insertion moves the caret, so a caret that
/// is elsewhere once the field shows the text is moved. It is not asked to
/// move before: Firefox answers an insertion before it has made it, takes the
/// caret along itself, and puts it at the start of the field when asked for a
/// place that its elements do not hold yet.
async fn read_back(
    connection: &Connection,
    element: &ObservedElement,
    place: &FieldPlace,
    text: &str,
) -> Result<bool, &'static str> {
    let field = text_proxy(connection, &element.key, TEXT)
        .await
        .ok_or(UNREADABLE)?;
    let after = place.start + text.chars().count() as i32;
    let mut moved = false;
    let mut patience = Patience::new(READBACK_DEADLINE);
    while !patience.is_spent() {
        if holds_edit(&field, place, text).await? {
            // The field may have come to hold less since it was last asked,
            // so the place is not held to its length.
            let shown = read_offsets(&field, i32::MAX)
                .await
                .map_err(|_| "the field's caret could not be read")?;
            if shown == (after, after) {
                return Ok(true);
            }
            // Text equal to the selection it replaces leaves the field as it
            // was but for the selection. While that stands, the edit has yet
            // to be made.
            let replaced = place.start == place.end || shown != (place.start, place.end);
            if replaced && !moved {
                // The caret is read again, whatever this answers.
                moved = field
                    .call("SetCaretOffset", &(after,))
                    .await
                    .unwrap_or(false);
            }
        }
        patience.answered();
        tokio::time::sleep(READBACK_POLL).await;
    }
    Ok(false)
}

/// Whether the field now holds the edit: the whole value where it was read
/// whole, otherwise the text at its place and a length that says nothing
/// else was removed or added, and for a password that length alone.
async fn holds_edit(
    field: &Proxy<'_>,
    place: &FieldPlace,
    text: &str,
) -> Result<bool, &'static str> {
    let characters = place
        .characters_after(text.chars().count())
        .ok_or("the field would hold more text than it can say")?;
    if place.password {
        let count: i32 = field
            .get_property("CharacterCount")
            .await
            .map_err(|_| UNREADABLE)?;
        return Ok(count == characters);
    }
    // Rich text that was emptied holds a line break, which the first text
    // entered can take the place of.
    if place.text.as_deref() == Ok("\n")
        && text != "\n"
        && holds_at(field, 0, text, characters - 1).await?
    {
        return Ok(true);
    }
    if !holds_at(field, place.start, text, characters).await? {
        return Ok(false);
    }
    let whole = place
        .text
        .as_deref()
        .ok()
        .and_then(|before| edited_value(before, place.start, place.end, text).ok());
    Ok(match whole {
        Some(whole) => read_as_it_is(field, 0, characters).await? == whole,
        None => true,
    })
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
    async fn edit_uses_the_selection_read_after_the_window_check() {
        use std::cell::Cell;

        let token = waldo_controller::test_batch::token();
        let selection = Cell::new((0, 0));
        let (_, place) = prepare_edit(
            async { Ok(()) },
            &token,
            || {
                selection.set((3, 5));
                Ok(())
            },
            async || Ok(selection.get()),
        )
        .await
        .unwrap();
        assert_eq!(place, (3, 5));
    }

    #[tokio::test]
    async fn stop_during_the_field_or_window_check_leaves_no_prepared_edit() {
        for stop_at in 0..3 {
            let cancellation = &waldo_controller::test_batch::token();
            let failure = prepare_edit(
                async {
                    if stop_at == 0 {
                        cancellation.cancel();
                    }
                    Ok(())
                },
                cancellation,
                || {
                    assert_ne!(stop_at, 0);
                    if stop_at == 1 {
                        cancellation.cancel();
                    }
                    Ok(())
                },
                async || {
                    assert_eq!(stop_at, 2);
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
