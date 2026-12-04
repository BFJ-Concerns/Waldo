//! Text entered by the semantic route: the edit a paste or the keyboard
//! makes, at the caret or in place of the selection, read back where the
//! field gives its text.

use std::time::Duration;

use zbus::{Connection, Proxy};

use waldo_action::{ActionExecution, ActionExecutionFailure};
use waldo_protocol::{ActionRoute, ElementHandle, ErrorCode, ProtocolError};

use super::{
    AccessibilityBackend, EDITABLE_TEXT, ObservedElement, TEXT,
    focused_field::{FieldPlace, PlaceUnread, edited_value, read_place, read_range, text_proxy},
    stale_target,
};

/// How long the field may take to answer the reads that place the entry.
const PLACE_TIMEOUT: Duration = Duration::from_millis(500);
/// How long the edit may take to be dispatched.
const DISPATCH_TIMEOUT: Duration = Duration::from_secs(1);
/// How long the field may take to show the entered text.
const READBACK_DEADLINE: Duration = Duration::from_secs(1);

/// How the edit is made through AT-SPI's EditableText.
#[derive(Debug, Eq, PartialEq)]
enum Edit {
    /// Delete the selection, then insert the text at its start. Only for
    /// ASCII text, whose length toolkits agree on whether they count bytes,
    /// UTF-16 units or characters.
    Insert,
    /// Set the whole field to the value the edit leaves, worked out from
    /// the field read whole.
    Replace(String),
}

/// How to make the edit `text` makes at `place`; otherwise why the semantic
/// route cannot make it.
fn edit_for(place: &FieldPlace, text: &str) -> Result<Edit, &'static str> {
    if text.is_ascii() {
        return Ok(Edit::Insert);
    }
    let before = place.text.as_deref().map_err(
        |_| "text beyond ASCII is entered by the semantic route only into a field it reads whole",
    )?;
    edited_value(before, place.start, place.end, text).map(Edit::Replace)
}

impl AccessibilityBackend {
    /// Enters `text` into `element`, the element found with focus, as a
    /// paste or the keyboard would: at its caret, or in place of its
    /// selection, leaving the rest of the field as it was, with the caret
    /// after the text. The field is read back for the text where it gives
    /// its text; otherwise the entry is receipted indeterminate.
    ///
    /// Focus seen to have left the field, or its window, refuses the entry
    /// as a changed focus, and focus that cannot be read refuses it as a
    /// stale target, with nothing entered. A field that offers no place to
    /// edit refuses it as unsupported, which leaves another route free to
    /// try.
    pub async fn enter_focused_text(
        &self,
        element: &ElementHandle,
        text: &str,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        let found = self.state.lock().ok().and_then(|state| {
            let element = state.registry.handles.get(element)?.clone();
            Some((state.connection.inner().clone(), element))
        });
        let (connection, element) = found.ok_or_else(|| {
            ActionExecutionFailure::not_executed(stale_target(
                "the focused accessibility element was retired",
            ))
        })?;
        let place = tokio::time::timeout(PLACE_TIMEOUT, read_place(&connection, &element))
            .await
            .unwrap_or(Err(PlaceUnread::FocusUnknown))
            .map_err(|unread| ActionExecutionFailure::not_executed(refusal(unread)))?;
        let edit = edit_for(&place, text).map_err(|reason| {
            ActionExecutionFailure::not_executed(ProtocolError::unsupported_capability(reason))
        })?;
        tokio::time::timeout(
            DISPATCH_TIMEOUT,
            dispatch(&connection, &element, &place, text, &edit),
        )
        .await
        .unwrap_or_else(|_| {
            Err(indeterminate(
                "the field did not answer the text entry in time",
            ))
        })?;
        match tokio::time::timeout(
            READBACK_DEADLINE,
            read_back(&connection, &element, &place, text, &edit),
        )
        .await
        {
            Ok(Ok(())) => Ok(ActionRoute::Accessibility.into()),
            Ok(Err(reason)) => Err(indeterminate(&format!(
                "the text was entered but could not be read back: {reason}"
            ))),
            Err(_) => Err(indeterminate(
                "the text was entered but the field did not show it before the deadline",
            )),
        }
    }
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

/// Makes `edit` and puts the caret after the text. A refusal before the
/// field changed sends nothing; any failure after it leaves the field in an
/// unknown state.
async fn dispatch(
    connection: &Connection,
    element: &ObservedElement,
    place: &FieldPlace,
    text: &str,
    edit: &Edit,
) -> Result<(), ActionExecutionFailure> {
    let editable = text_proxy(connection, &element.key, EDITABLE_TEXT)
        .await
        .ok_or_else(|| {
            ActionExecutionFailure::not_executed(ProtocolError::unsupported_capability(
                "accessibility element does not expose editable text",
            ))
        })?;
    let mut changed = false;
    match edit {
        Edit::Insert => {
            if place.start < place.end {
                step(
                    &mut changed,
                    "DeleteText",
                    editable.call("DeleteText", &(place.start, place.end)).await,
                )?;
            }
            let length = i32::try_from(text.len())
                .map_err(|_| ActionExecutionFailure::not_executed(too_long()))?;
            step(
                &mut changed,
                "InsertText",
                editable
                    .call("InsertText", &(place.start, text, length))
                    .await,
            )?;
        }
        Edit::Replace(value) => {
            step(
                &mut changed,
                "SetTextContents",
                editable.call("SetTextContents", &(value.as_str(),)).await,
            )?;
        }
    }
    // Toolkits differ on whether an insertion moves the caret; the keyboard
    // and a paste leave it after the text, so the next entry follows it.
    if let Some(caret) = text_proxy(connection, &element.key, TEXT).await {
        let after = place.start + text.chars().count() as i32;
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
    edit: &Edit,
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
        if holds_edit(&field, place, text, edit, inserted, expected_count).await? {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Whether the field now holds the edit: the whole value where it was read
/// whole, otherwise the text at its place and a length that says nothing
/// else was removed or added.
async fn holds_edit(
    field: &Proxy<'_>,
    place: &FieldPlace,
    text: &str,
    edit: &Edit,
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
    let whole = match (edit, &place.text) {
        (Edit::Replace(value), _) => Some(value.clone()),
        (Edit::Insert, Ok(before)) => edited_value(before, place.start, place.end, text).ok(),
        (Edit::Insert, Err(_)) => None,
    };
    Ok(match whole {
        Some(whole) => read_range(field, 0, count).await? == whole,
        None => read_range(field, place.start, place.start + inserted).await? == text,
    })
}

#[cfg(test)]
mod tests {
    use super::{Edit, FieldPlace, edit_for};

    fn place(text: Result<&str, &'static str>, start: i32, end: i32) -> FieldPlace {
        FieldPlace {
            start,
            end,
            characters: 5,
            password: false,
            text: text.map(str::to_owned),
        }
    }

    #[test]
    fn ascii_is_inserted_and_other_text_replaces_a_field_read_whole() {
        assert_eq!(edit_for(&place(Ok("alpha"), 5, 5), "!"), Ok(Edit::Insert));
        assert_eq!(edit_for(&place(Err("long"), 2, 4), "ok"), Ok(Edit::Insert));
        assert_eq!(
            edit_for(&place(Ok("alpha"), 0, 2), "λ"),
            Ok(Edit::Replace("λpha".to_owned()))
        );
        assert!(
            edit_for(&place(Err("long"), 0, 0), "λ")
                .unwrap_err()
                .contains("reads whole")
        );
    }
}
