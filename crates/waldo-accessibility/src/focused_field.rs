//! Reading the field that has focus: where an edit of it goes, and what it
//! holds, for the routes that enter text there and read it back.

use atspi_common::{Role, State, StateSet};
use zbus::{
    Connection, Proxy,
    proxy::{Builder, CacheProperties},
};

use super::{
    ACCESSIBLE, APPLICATION, APPLICATION_ROOT, CHROMIUM, MAX_TEXT_CHARACTERS, ObjectKey,
    ObservedElement, TEXT,
};

pub(crate) const UNREADABLE: &str = "the focused field could not be read";
pub(crate) const MASKED: &str =
    "the focused field is a password field, which does not give its text";

/// Where text entered into the focused field goes, and what the field held
/// there, read while it had focus.
pub(crate) struct FieldPlace {
    /// The character offsets of the selection the entry replaces; equal at
    /// the caret, where nothing is selected.
    pub start: i32,
    pub end: i32,
    /// How many characters the field held.
    pub characters: i32,
    /// Whether the field is a password field, whose text reads masked.
    pub password: bool,
    /// The field's whole text, or why it could not be read: a password
    /// field, or one longer than an observation shows.
    pub text: Result<String, &'static str>,
    /// Whether the place may be inside something embedded in the field's
    /// text, as a paragraph, a list or a link is in rich text. The field's
    /// own offsets reach no further than the whole of it, so an edit made at
    /// them would replace it.
    pub embedded: bool,
}

impl FieldPlace {
    /// How many characters the field holds once `inserted` of them replace
    /// the selection, or `None` past what AT-SPI can count.
    pub(crate) fn characters_after(&self, inserted: usize) -> Option<i32> {
        i32::try_from(inserted)
            .ok()?
            .checked_add(self.characters - (self.end - self.start))
    }

    /// Whether the field holds more than is read of it whole.
    pub(crate) fn is_long(&self) -> bool {
        usize::try_from(self.characters).is_ok_and(|characters| characters > MAX_TEXT_CHARACTERS)
    }
}

/// Why the place of an entry into the focused field was not read.
pub(crate) enum PlaceUnread {
    /// Focus was seen to have left the field, or its window.
    FocusMoved(&'static str),
    /// Whether the field still has focus could not be read.
    FocusUnknown,
    /// The field gives no place for text to go, for the reason given.
    NoPlace(&'static str),
}

/// Reads where text entered into `element` goes while it still has focus.
pub(crate) async fn read_place(
    connection: &Connection,
    element: &ObservedElement,
) -> Result<FieldPlace, PlaceUnread> {
    let accessible = text_proxy(connection, &element.key, ACCESSIBLE)
        .await
        .ok_or(PlaceUnread::NoPlace(UNREADABLE))?;
    let states: StateSet = accessible.call("GetState", &()).await.map_err(unread)?;
    if !states.contains(State::Editable) {
        return Err(PlaceUnread::NoPlace(
            "the focused element is not an editable text field",
        ));
    }
    let role: Role = accessible.call("GetRole", &()).await.map_err(unread)?;
    let text = text_proxy(connection, &element.key, TEXT)
        .await
        .ok_or(PlaceUnread::NoPlace(UNREADABLE))?;
    let characters: i32 = text.get_property("CharacterCount").await.map_err(unread)?;
    let password = role == Role::PasswordText;
    let value = if password {
        Err(MASKED)
    } else {
        read_whole_text(&text, characters).await
    };
    let place = read_offsets(&text, characters).await;
    let embedded = match (&place, &value) {
        _ if password => false,
        (Ok((start, end)), Ok(value)) => value
            .chars()
            .take(after_place(*end, characters) as usize)
            .skip(*start as usize)
            .any(|character| character == EMBEDDED),
        (Ok((start, end)), Err(_)) => read_range(&text, *start, after_place(*end, characters))
            .await
            .map_or(true, |beside| beside.contains(EMBEDDED)),
        (Err(_), _) => false,
    };
    require_focus(connection, element).await?;
    let (start, end) = place?;
    Ok(FieldPlace {
        start,
        end,
        characters,
        password,
        text: value,
        embedded,
    })
}

/// What a field's text holds in the place of each thing embedded in it.
const EMBEDDED: char = '\u{fffc}';

/// The offset past the character that follows a place ending at `end`, which
/// is where a caret inside something embedded is said to be.
fn after_place(end: i32, characters: i32) -> i32 {
    end.saturating_add(1).min(characters)
}

async fn require_focus(
    connection: &Connection,
    element: &ObservedElement,
) -> Result<(), PlaceUnread> {
    match focus_held(connection, element).await {
        Some(true) => {}
        Some(false) => {
            return Err(PlaceUnread::FocusMoved(
                "the focused field lost focus, or its window did, before the text was entered",
            ));
        }
        None => return Err(PlaceUnread::FocusUnknown),
    }
    Ok(())
}

fn unread(_: zbus::Error) -> PlaceUnread {
    PlaceUnread::NoPlace(UNREADABLE)
}

pub(crate) async fn read_offsets(
    text: &Proxy<'_>,
    characters: i32,
) -> Result<(i32, i32), PlaceUnread> {
    let (start, end) = match text
        .call::<_, _, i32>("GetNSelections", &())
        .await
        .map_err(unread)?
    {
        0 => {
            let caret: i32 = text.get_property("CaretOffset").await.map_err(unread)?;
            (caret, caret)
        }
        1 => text.call("GetSelection", &(0_i32,)).await.map_err(unread)?,
        _ => {
            return Err(PlaceUnread::NoPlace(
                "the focused field has more than one selection",
            ));
        }
    };
    if !(0 <= start && start <= end && end <= characters) {
        return Err(PlaceUnread::NoPlace(UNPLACED));
    }
    Ok((start, end))
}

const UNPLACED: &str = "the focused field's caret or selection lies outside its text";

/// Whether `element` has focus and still carries the identity it was found
/// with, in a window that is active; `None` where that could not be read.
/// Chromium may go on saying that a window is not active after it was given
/// the focus, so there that is left to the caller.
pub(crate) async fn focus_held(connection: &Connection, element: &ObservedElement) -> Option<bool> {
    let accessible = text_proxy(connection, &element.key, ACCESSIBLE).await?;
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
    if !states.contains(State::Active) {
        let application = ObjectKey {
            path: APPLICATION_ROOT.to_owned(),
            ..element.key.clone()
        };
        let application = text_proxy(connection, &application, APPLICATION).await?;
        let toolkit: Option<String> = application.get_property("ToolkitName").await.ok();
        if toolkit.as_deref() != Some(CHROMIUM) {
            return Some(false);
        }
    }
    let states: StateSet = accessible.call("GetState", &()).await.ok()?;
    Some(states.contains(State::Focused))
}

/// A proxy for `interface` on `key` that reads every property afresh.
pub(crate) async fn text_proxy<'a>(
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

/// The whole text a Text proxy holds, where it is no longer than an
/// observation shows.
pub(crate) async fn read_text(proxy: &Proxy<'_>) -> Result<String, &'static str> {
    let length: i32 = proxy
        .get_property("CharacterCount")
        .await
        .map_err(|_| UNREADABLE)?;
    read_whole_text(proxy, length).await
}

async fn read_whole_text(proxy: &Proxy<'_>, length: i32) -> Result<String, &'static str> {
    let characters = usize::try_from(length).map_err(|_| UNREADABLE)?;
    if characters > MAX_TEXT_CHARACTERS {
        return Err("the focused field holds more than 512 characters");
    }
    read_range(proxy, 0, length).await
}

/// Whether the field now holds `characters` characters, with `text` at
/// `start`: what an edit leaves in a field too long to read whole. The length
/// is asked first, so a long text is read only once it can be there.
pub(crate) async fn holds_at(
    field: &Proxy<'_>,
    start: i32,
    text: &str,
    characters: i32,
) -> Result<bool, &'static str> {
    let count: i32 = field
        .get_property("CharacterCount")
        .await
        .map_err(|_| UNREADABLE)?;
    if count != characters {
        return Ok(false);
    }
    let end = start + text.chars().count() as i32;
    Ok(read_as_it_is(field, start, end).await? == text)
}

/// The characters from `start` to `end` of a Text proxy.
pub(crate) async fn read_range(
    proxy: &Proxy<'_>,
    start: i32,
    end: i32,
) -> Result<String, &'static str> {
    let text = read_as_it_is(proxy, start, end).await?;
    if i32::try_from(text.chars().count()) == Ok(end - start) {
        Ok(text)
    } else {
        Err(UNREADABLE)
    }
}

/// What a Text proxy holds from `start` to `end`, which is less where the
/// field has come to hold fewer characters than when it was last asked.
pub(crate) async fn read_as_it_is(
    proxy: &Proxy<'_>,
    start: i32,
    end: i32,
) -> Result<String, &'static str> {
    proxy
        .call("GetText", &(start, end))
        .await
        .map_err(|_| UNREADABLE)
}

/// The value `before` takes when `insertion` replaces its characters from
/// `start` to `end`: the caret where the two are equal.
pub(crate) fn edited_value(
    before: &str,
    start: i32,
    end: i32,
    insertion: &str,
) -> Result<String, &'static str> {
    let mut offsets: Vec<_> = before.char_indices().map(|(offset, _)| offset).collect();
    offsets.push(before.len());
    let offset = |index: i32| {
        usize::try_from(index)
            .ok()
            .and_then(|index| offsets.get(index).copied())
            .ok_or(UNPLACED)
    };
    let (start, end) = (offset(start)?, offset(end)?);
    if start > end {
        return Err(UNPLACED);
    }
    Ok(format!("{}{insertion}{}", &before[..start], &before[end..]))
}

#[cfg(test)]
mod tests {
    use super::edited_value;

    #[test]
    fn an_edit_replaces_the_selection_or_inserts_at_the_caret_by_character() {
        assert_eq!(
            edited_value("before café after", 7, 11, "λ").as_deref(),
            Ok("before λ after")
        );
        assert_eq!(edited_value("é", 1, 1, "λ").as_deref(), Ok("éλ"));
        assert_eq!(edited_value("é", 0, 1, "é").as_deref(), Ok("é"));
        assert!(
            edited_value("é", 2, 2, "λ")
                .unwrap_err()
                .contains("outside")
        );
        assert!(
            edited_value("é", 1, 0, "λ")
                .unwrap_err()
                .contains("outside")
        );
    }
}
