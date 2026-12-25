use zbus::Connection;

use waldo_protocol::{ElementHandle, ErrorCode, ProtocolError};

use super::{
    AccessibilityBackend, MAX_TEXT_CHARACTERS, ObservedElement, TEXT,
    focused_field::{
        FieldPlace, PlaceUnread, UNREADABLE, edited_value, focus_held, holds_at, read_place,
        read_range, read_text, text_proxy,
    },
    stale_target,
};

/// Readback for one paste into the element that had focus before dispatch.
pub struct FocusedPaste {
    connection: Connection,
    element: ObservedElement,
    expected: Pasted,
}

/// What the field holds once a paste has arrived in it.
#[derive(Debug, PartialEq)]
enum Pasted {
    /// The field's whole value, where it is short enough to compare whole.
    Whole(String),
    /// The pasted text at its place, in a field of just the length the paste
    /// leaves. Before the paste the field did not read so: its length was
    /// another, or the selection held other text.
    Placed {
        start: i32,
        text: String,
        characters: i32,
    },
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
        let selection = if replaces_as_much(&place, insertion) && place.is_long() {
            let Some(text) = text_proxy(&connection, &element.key, TEXT).await else {
                return Ok(PasteReadback::Unavailable(UNREADABLE.to_owned()));
            };
            match read_range(&text, place.start, place.end).await {
                Ok(selection) => Some(selection),
                Err(reason) => return Ok(PasteReadback::Unavailable(reason.to_owned())),
            }
        } else {
            None
        };
        Ok(match pasted(&place, selection.as_deref(), insertion) {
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
    /// How many characters the field holds once the paste has arrived.
    pub fn characters_expected(&self) -> usize {
        match &self.expected {
            Pasted::Whole(value) => value.chars().count(),
            Pasted::Placed { characters, .. } => usize::try_from(*characters).unwrap_or_default(),
        }
    }

    /// Confirms on the original element, while it still has focus, that the
    /// field holds what the paste should leave.
    pub async fn confirmed(&self) -> bool {
        if focus_held(&self.connection, &self.element).await != Some(true) {
            return false;
        }
        let Some(text) = text_proxy(&self.connection, &self.element.key, TEXT).await else {
            return false;
        };
        match &self.expected {
            Pasted::Whole(value) => read_text(&text).await.as_ref() == Ok(value),
            Pasted::Placed {
                start,
                text: pasted,
                characters,
            } => holds_at(&text, *start, pasted, *characters).await == Ok(true),
        }
    }
}

/// Whether `insertion` is as long as the selection it replaces, so that the
/// field's length does not show whether it arrived.
fn replaces_as_much(place: &FieldPlace, insertion: &str) -> bool {
    place.start < place.end
        && place.characters_after(insertion.chars().count()) == Some(place.characters)
}

/// What a paste of `insertion` should leave in the field read at `place`;
/// otherwise why readback could not tell that from what the field held
/// before. `selection` is the text the paste replaces, where the field is too
/// long to have been read whole and its length would not show the paste.
fn pasted(
    place: &FieldPlace,
    selection: Option<&str>,
    insertion: &str,
) -> Result<Pasted, &'static str> {
    const UNCHANGED: &str = "the text equals the selection it replaces, so the field reads the same whether or not the paste arrives";
    match &place.text {
        Ok(before) => {
            let expected = edited_value(before, place.start, place.end, insertion)?;
            if expected == *before {
                return Err(UNCHANGED);
            }
            if expected.chars().nth(MAX_TEXT_CHARACTERS).is_none() {
                return Ok(Pasted::Whole(expected));
            }
        }
        Err(reason) if !place.is_long() || place.password => return Err(reason),
        Err(_) if selection == Some(insertion) || insertion.is_empty() => return Err(UNCHANGED),
        Err(_) => {}
    }
    Ok(Pasted::Placed {
        start: place.start,
        text: insertion.to_owned(),
        characters: place
            .characters_after(insertion.chars().count())
            .ok_or("the field would hold more text than it can say")?,
    })
}

#[cfg(test)]
mod tests {
    use super::{FieldPlace, Pasted, pasted, replaces_as_much};

    fn place(text: &str, start: i32, end: i32) -> FieldPlace {
        FieldPlace {
            start,
            end,
            characters: text.chars().count() as i32,
            password: false,
            text: Ok(text.to_owned()),
            embedded: false,
        }
    }

    /// A field of `characters`, more than are read whole.
    fn long(characters: i32, start: i32, end: i32) -> FieldPlace {
        FieldPlace {
            characters,
            text: Err("the focused field holds more than 512 characters"),
            ..place("", start, end)
        }
    }

    fn placed(start: i32, text: &str, characters: i32) -> Result<Pasted, &'static str> {
        Ok(Pasted::Placed {
            start,
            text: text.to_owned(),
            characters,
        })
    }

    #[test]
    fn a_paste_is_read_back_only_where_it_changes_a_field_that_can_be_read() {
        assert_eq!(
            pasted(&place("before café after", 7, 11), None, "λ"),
            Ok(Pasted::Whole("before λ after".into()))
        );
        assert!(
            pasted(&place("é", 0, 1), None, "é")
                .unwrap_err()
                .contains("equals the selection")
        );
        let password = FieldPlace {
            password: true,
            text: Err("the focused field is a password field, which does not give its text"),
            ..place("", 0, 0)
        };
        for characters in [0, 600] {
            let password = FieldPlace {
                characters,
                text: password.text.clone(),
                ..password
            };
            assert!(
                pasted(&password, None, "x")
                    .unwrap_err()
                    .contains("password")
            );
        }
    }

    #[test]
    fn a_long_paste_is_looked_for_at_its_place_with_the_length_it_leaves() {
        let text = "é".repeat(513);
        assert_eq!(
            pasted(&place("ab", 1, 1), None, &text),
            placed(1, &text, 515)
        );
        assert_eq!(
            pasted(&long(900, 40, 50), None, "λx"),
            placed(40, "λx", 892)
        );
    }

    #[test]
    fn a_long_field_whose_length_would_not_change_needs_another_selection() {
        let field = long(900, 40, 43);
        assert!(replaces_as_much(&field, "new"));
        assert!(!replaces_as_much(&field, "newer"));
        assert!(!replaces_as_much(&long(900, 40, 40), ""));
        assert_eq!(pasted(&field, Some("old"), "new"), placed(40, "new", 900));
        assert!(
            pasted(&field, Some("new"), "new")
                .unwrap_err()
                .contains("equals the selection")
        );
    }
}
