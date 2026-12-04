use atspi_common::{Role, State, StateSet};
use zbus::{
    Connection, Proxy,
    proxy::{Builder, CacheProperties},
};

use super::{
    ACCESSIBLE, AccessibilityBackend, MAX_TEXT_CHARACTERS, ObjectKey, ObservedElement, TEXT,
};

/// Readback for one paste into the element that held focus before dispatch.
pub struct FocusedPaste {
    connection: Connection,
    element: ObservedElement,
    expected: String,
}

impl AccessibilityBackend {
    /// Prepares readback for a paste that replaces the selection or inserts
    /// at the caret. Without a readable, changing value there is no evidence
    /// that this paste changed the field.
    pub async fn prepare_focused_paste(&self, insertion: &str) -> Option<FocusedPaste> {
        let (connection, element) = {
            let state = self.state.lock().ok()?;
            let element = state.registry.handles.get(state.focused.as_ref()?)?.clone();
            (state.connection.inner().clone(), element)
        };
        if !is_focused_editable(&connection, &element).await? {
            return None;
        }
        let text = text_proxy(&connection, &element.key, TEXT).await?;
        let before = read_text(&text).await?;
        let (start, end) = match text.call::<_, _, i32>("GetNSelections", &()).await.ok()? {
            0 => {
                let caret: i32 = text.get_property("CaretOffset").await.ok()?;
                (caret, caret)
            }
            1 => text.call("GetSelection", &(0_i32,)).await.ok()?,
            _ => return None,
        };
        let expected = inserted_value(&before, start, end, insertion)?;
        Some(FocusedPaste {
            connection,
            element,
            expected,
        })
    }
}

impl FocusedPaste {
    /// Confirms the exact value on the original element while it still has focus.
    pub async fn confirmed(&self) -> bool {
        if !is_focused_editable(&self.connection, &self.element)
            .await
            .unwrap_or(false)
        {
            return false;
        }
        let Some(text) = text_proxy(&self.connection, &self.element.key, TEXT).await else {
            return false;
        };
        read_text(&text).await.as_ref() == Some(&self.expected)
    }
}

async fn is_focused_editable(connection: &Connection, element: &ObservedElement) -> Option<bool> {
    let accessible = text_proxy(connection, &element.key, ACCESSIBLE).await?;
    let states: StateSet = accessible.call("GetState", &()).await.ok()?;
    if !states.contains(State::Focused) || !states.contains(State::Editable) {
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
    let role: Role = accessible.call("GetRole", &()).await.ok()?;
    if role == Role::PasswordText {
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

async fn read_text(proxy: &Proxy<'_>) -> Option<String> {
    let length: i32 = proxy.get_property("CharacterCount").await.ok()?;
    let characters = usize::try_from(length).ok()?;
    if characters > MAX_TEXT_CHARACTERS {
        return None;
    }
    let text: String = proxy.call("GetText", &(0_i32, length)).await.ok()?;
    (text.chars().count() == characters).then_some(text)
}

fn inserted_value(before: &str, start: i32, end: i32, insertion: &str) -> Option<String> {
    let mut offsets: Vec<_> = before.char_indices().map(|(offset, _)| offset).collect();
    offsets.push(before.len());
    let start = *offsets.get(usize::try_from(start).ok()?)?;
    let end = *offsets.get(usize::try_from(end).ok()?)?;
    let selected = before.get(start..end)?;
    if selected == insertion
        || insertion.chars().take(MAX_TEXT_CHARACTERS + 1).count() + before.chars().count()
            - selected.chars().count()
            > MAX_TEXT_CHARACTERS
    {
        return None;
    }
    Some(format!("{}{insertion}{}", &before[..start], &before[end..]))
}

#[cfg(test)]
mod tests {
    use super::inserted_value;

    #[test]
    fn paste_replaces_character_offsets_and_requires_a_changed_value() {
        assert_eq!(
            inserted_value("before café after", 7, 11, "λ").as_deref(),
            Some("before λ after")
        );
        assert_eq!(inserted_value("é", 1, 1, "λ").as_deref(), Some("éλ"));
        assert_eq!(inserted_value("é", 0, 1, "é"), None);
        assert_eq!(inserted_value("é", 2, 2, "λ"), None);
        assert_eq!(inserted_value("é", 1, 0, "λ"), None);
    }
}
