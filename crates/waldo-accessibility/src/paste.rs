use zbus::Connection;

use waldo_protocol::{ElementHandle, ErrorCode, ProtocolError};

use super::{
    AccessibilityBackend, MAX_TEXT_CHARACTERS, ObservedElement, TEXT,
    focused_field::{
        FieldPlace, PlaceUnread, edited_value, focus_held, read_place, read_text, text_proxy,
    },
    stale_target,
};

/// Readback for one paste into the element that had focus before dispatch.
pub struct FocusedPaste {
    connection: Connection,
    element: ObservedElement,
    expected: String,
}

/// What reading the focused field back after a paste can show, worked out
/// before the paste.
pub enum PasteReadback {
    /// The field was read, and the paste should leave it holding the value
    /// this carries.
    Expected(FocusedPaste),
    /// No readback can show whether the paste arrived, for the reason given.
    Unavailable(String),
}

impl AccessibilityBackend {
    /// Prepares readback for a paste into `element`, the element that has
    /// focus, that replaces its selection or inserts at its caret. Without a
    /// readable value that the paste would change there is no evidence that
    /// the paste changed the field, and the readback says why. Focus seen to
    /// have left the field, or its window, refuses the paste as a changed
    /// focus, and focus that cannot be read refuses it as a stale target, so
    /// nothing is sent to wherever focus went.
    pub async fn prepare_paste(
        &self,
        element: &ElementHandle,
        insertion: &str,
    ) -> Result<PasteReadback, ProtocolError> {
        let found = self.state.lock().ok().and_then(|state| {
            let element = state.registry.handles.get(element)?.clone();
            Some((state.connection.inner().clone(), element))
        });
        let Some((connection, element)) = found else {
            return Err(stale_target(
                "the focused accessibility element was retired",
            ));
        };
        let place = match read_place(&connection, &element).await {
            Ok(place) => place,
            Err(PlaceUnread::FocusMoved(reason)) => {
                return Err(ProtocolError::focus_changed(format!(
                    "{reason}; nothing was pasted"
                )));
            }
            Err(PlaceUnread::FocusUnknown) => {
                return Err(ProtocolError {
                    code: ErrorCode::StaleAccessibilityTarget,
                    message: "whether the focused field still had focus could not be read; nothing was pasted".to_owned(),
                    retryable: true,
                });
            }
            Err(PlaceUnread::NoPlace(reason)) => {
                return Ok(PasteReadback::Unavailable(reason.to_owned()));
            }
        };
        Ok(match pasted_value(&place, insertion) {
            Ok(expected) => PasteReadback::Expected(FocusedPaste {
                connection,
                element,
                expected,
            }),
            Err(reason) => PasteReadback::Unavailable(reason.to_owned()),
        })
    }
}

impl AccessibilityBackend {
    /// Whether the issued handle still names a focused field in an active
    /// window. A retired handle or failed read has unknown focus.
    pub async fn focused_element_held(&self, handle: &ElementHandle) -> Option<bool> {
        let (connection, element) = {
            let state = self.state.lock().ok()?;
            (
                state.connection.inner().clone(),
                state.registry.handles.get(handle)?.clone(),
            )
        };
        focus_held(&connection, &element).await
    }
}

impl FocusedPaste {
    /// Confirms the exact value on the original element while it still has focus.
    pub async fn confirmed(&self) -> bool {
        if focus_held(&self.connection, &self.element).await != Some(true) {
            return false;
        }
        let Some(text) = text_proxy(&self.connection, &self.element.key, TEXT).await else {
            return false;
        };
        read_text(&text).await.as_ref() == Ok(&self.expected)
    }
}

/// The value a paste of `insertion` should leave in the field read at
/// `place`; otherwise why readback could not tell that value from what the
/// field held before.
fn pasted_value(place: &FieldPlace, insertion: &str) -> Result<String, &'static str> {
    let before = place.text.as_deref().map_err(|reason| *reason)?;
    let expected = edited_value(before, place.start, place.end, insertion)?;
    if expected == before {
        return Err(
            "the text equals the selection it replaces, so the field reads the same whether or not the paste arrives",
        );
    }
    if expected.chars().take(MAX_TEXT_CHARACTERS + 1).count() > MAX_TEXT_CHARACTERS {
        return Err("the field would hold more than 512 characters after the paste");
    }
    Ok(expected)
}

#[cfg(test)]
mod tests {
    use super::{FieldPlace, pasted_value};

    fn place(text: &str, start: i32, end: i32) -> FieldPlace {
        FieldPlace {
            start,
            end,
            characters: text.chars().count() as i32,
            password: false,
            text: Ok(text.to_owned()),
        }
    }

    #[test]
    fn a_paste_is_read_back_only_where_it_changes_a_field_read_whole() {
        assert_eq!(
            pasted_value(&place("before café after", 7, 11), "λ").as_deref(),
            Ok("before λ after")
        );
        assert!(
            pasted_value(&place("é", 0, 1), "é")
                .unwrap_err()
                .contains("equals the selection")
        );
        assert!(
            pasted_value(&place("", 0, 0), &"x".repeat(513))
                .unwrap_err()
                .contains("more than 512")
        );
        let unread = FieldPlace {
            text: Err("the focused field is a password field, which does not give its text"),
            ..place("", 0, 0)
        };
        assert!(pasted_value(&unread, "x").unwrap_err().contains("password"));
    }
}
