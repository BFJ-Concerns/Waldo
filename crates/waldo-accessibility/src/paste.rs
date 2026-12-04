use atspi_common::{Role, State, StateSet};
use zbus::{
    Connection, Proxy,
    proxy::{Builder, CacheProperties},
};

use waldo_protocol::ElementHandle;

use super::{
    ACCESSIBLE, AccessibilityBackend, MAX_TEXT_CHARACTERS, ObjectKey, ObservedElement, TEXT,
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

const UNREADABLE: &str = "the focused field could not be read";

impl AccessibilityBackend {
    /// Prepares readback for a paste into `element`, the element that has
    /// focus, that replaces its selection or inserts at its caret. Without a
    /// readable value that the paste would change there is no evidence that
    /// the paste changed the field, and the readback says why.
    pub async fn prepare_paste(&self, element: &ElementHandle, insertion: &str) -> PasteReadback {
        let found = self.state.lock().ok().and_then(|state| {
            let element = state.registry.handles.get(element)?.clone();
            Some((state.connection.inner().clone(), element))
        });
        let Some((connection, element)) = found else {
            return PasteReadback::Unavailable(UNREADABLE.to_owned());
        };
        match expected_value(&connection, &element, insertion).await {
            Ok(expected) => PasteReadback::Expected(FocusedPaste {
                connection,
                element,
                expected,
            }),
            Err(reason) => PasteReadback::Unavailable(reason.to_owned()),
        }
    }
}

impl FocusedPaste {
    /// Whether the field still has focus in an active window; `None` where
    /// that could not be read.
    pub async fn focus_held(&self) -> Option<bool> {
        focus_held(&self.connection, &self.element).await
    }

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

/// The value a paste of `insertion` should leave in `element`, read now;
/// otherwise why readback cannot show the paste arriving.
async fn expected_value(
    connection: &Connection,
    element: &ObservedElement,
    insertion: &str,
) -> Result<String, &'static str> {
    match focus_held(connection, element).await {
        Some(true) => {}
        Some(false) => return Err("the focused element lost focus before the paste"),
        None => return Err(UNREADABLE),
    }
    let accessible = text_proxy(connection, &element.key, ACCESSIBLE)
        .await
        .ok_or(UNREADABLE)?;
    let states: StateSet = accessible
        .call("GetState", &())
        .await
        .map_err(|_| UNREADABLE)?;
    if !states.contains(State::Editable) {
        return Err("the focused element is not an editable text field");
    }
    let role: Role = accessible
        .call("GetRole", &())
        .await
        .map_err(|_| UNREADABLE)?;
    if role == Role::PasswordText {
        return Err("the focused field is a password field, which does not give its text");
    }
    let text = text_proxy(connection, &element.key, TEXT)
        .await
        .ok_or(UNREADABLE)?;
    let before = read_text(&text).await?;
    let (start, end) = match text
        .call::<_, _, i32>("GetNSelections", &())
        .await
        .map_err(|_| UNREADABLE)?
    {
        0 => {
            let caret: i32 = text
                .get_property("CaretOffset")
                .await
                .map_err(|_| UNREADABLE)?;
            (caret, caret)
        }
        1 => text
            .call("GetSelection", &(0_i32,))
            .await
            .map_err(|_| UNREADABLE)?,
        _ => return Err("the focused field has more than one selection"),
    };
    inserted_value(&before, start, end, insertion)
}

/// Whether `element` has focus and still carries the identity it was found
/// with, in a window that is active; `None` where that could not be read.
async fn focus_held(connection: &Connection, element: &ObservedElement) -> Option<bool> {
    let accessible = text_proxy(connection, &element.key, ACCESSIBLE).await?;
    let states: StateSet = accessible.call("GetState", &()).await.ok()?;
    if !states.contains(State::Focused) {
        return Some(false);
    }
    if let Some(expected_id) = &element.accessible_id
        && accessible
            .get_property::<String>("AccessibleId")
            .await
            .ok()?
            != *expected_id
    {
        return Some(false);
    }
    let window = text_proxy(connection, &element.window_root, ACCESSIBLE).await?;
    let states: StateSet = window.call("GetState", &()).await.ok()?;
    Some(states.contains(State::Active))
}

async fn text_proxy<'a>(
    connection: &Connection,
    key: &'a ObjectKey,
    interface: &'static str,
) -> Option<Proxy<'a>> {
    Builder::new(connection)
        .destination(key.name.as_str())
        .ok()?
        .path(key.path.as_str())
        .ok()?
        .interface(interface)
        .ok()?
        .cache_properties(CacheProperties::No)
        .build()
        .await
        .ok()
}

async fn read_text(proxy: &Proxy<'_>) -> Result<String, &'static str> {
    let length: i32 = proxy
        .get_property("CharacterCount")
        .await
        .map_err(|_| UNREADABLE)?;
    let characters = usize::try_from(length).map_err(|_| UNREADABLE)?;
    if characters > MAX_TEXT_CHARACTERS {
        return Err("the focused field holds more than 512 characters");
    }
    let text: String = proxy
        .call("GetText", &(0_i32, length))
        .await
        .map_err(|_| UNREADABLE)?;
    if text.chars().count() == characters {
        Ok(text)
    } else {
        Err(UNREADABLE)
    }
}

/// The value replacing the characters from `start` to `end` of `before`
/// with `insertion` leaves; otherwise why readback could not tell that
/// value from what the field held before.
fn inserted_value(
    before: &str,
    start: i32,
    end: i32,
    insertion: &str,
) -> Result<String, &'static str> {
    const UNPLACED: &str = "the focused field's caret or selection lies outside its text";
    let mut offsets: Vec<_> = before.char_indices().map(|(offset, _)| offset).collect();
    offsets.push(before.len());
    let offset = |index: i32| {
        usize::try_from(index)
            .ok()
            .and_then(|index| offsets.get(index).copied())
            .ok_or(UNPLACED)
    };
    let (start, end) = (offset(start)?, offset(end)?);
    let selected = before.get(start..end).ok_or(UNPLACED)?;
    if selected == insertion {
        return Err(
            "the text equals the selection it replaces, so the field reads the same whether or not the paste arrives",
        );
    }
    if insertion.chars().take(MAX_TEXT_CHARACTERS + 1).count() + before.chars().count()
        - selected.chars().count()
        > MAX_TEXT_CHARACTERS
    {
        return Err("the field would hold more than 512 characters after the paste");
    }
    Ok(format!("{}{insertion}{}", &before[..start], &before[end..]))
}

#[cfg(test)]
mod tests {
    use super::inserted_value;

    #[test]
    fn paste_replaces_character_offsets_and_requires_a_changed_value() {
        assert_eq!(
            inserted_value("before café after", 7, 11, "λ").as_deref(),
            Ok("before λ after")
        );
        assert_eq!(inserted_value("é", 1, 1, "λ").as_deref(), Ok("éλ"));
        assert!(
            inserted_value("é", 0, 1, "é")
                .unwrap_err()
                .contains("equals the selection")
        );
        assert!(
            inserted_value("é", 2, 2, "λ")
                .unwrap_err()
                .contains("outside")
        );
        assert!(
            inserted_value("é", 1, 0, "λ")
                .unwrap_err()
                .contains("outside")
        );
        assert!(
            inserted_value("", 0, 0, &"x".repeat(513))
                .unwrap_err()
                .contains("more than 512")
        );
    }
}
