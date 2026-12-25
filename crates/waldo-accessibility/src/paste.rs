//! Whether a paste arrived in the field that had focus, told by reading what
//! the field holds around the place before it and after.

use std::time::Duration;

use zbus::{Connection, Proxy};

use waldo_protocol::{ElementHandle, ErrorCode, ProtocolError};

use super::{
    AccessibilityBackend, ObservedElement, TEXT,
    focused_field::{
        FieldPlace, MASKED, PlaceUnread, UNREADABLE, focus_held, read_place, text_proxy,
    },
    rich_text::{Passage, Stretch, as_read, read_passage, unfilled},
    stale_target,
};

/// How long one read of what is embedded in the field may take before a paste.
/// The caller refuses the paste where preparing it takes too long, and much
/// being embedded is no reason to refuse one.
const EMBEDDED_TIMEOUT: Duration = Duration::from_millis(60);

/// Readback for one paste into the element that had focus before dispatch.
pub struct FocusedPaste {
    connection: Connection,
    element: ObservedElement,
    /// How many characters the field held.
    characters: i32,
    stretch: Stretch,
    /// Whether what is embedded in the stretch is read too.
    within: bool,
    expected: Expected,
}

/// What the stretch of a field around the place holds before a paste, and
/// the text the paste puts there.
#[derive(Clone, Debug, PartialEq)]
struct Expected {
    before: Passage,
    insertion: String,
}

/// What reading the focused field back after a paste can show, worked out
/// before the paste.
pub enum PasteReadback {
    /// The field was read, and the paste should leave it holding the value
    /// this carries.
    Expected(Box<FocusedPaste>),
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
        if place.password {
            return Ok(PasteReadback::Unavailable(MASKED.to_owned()));
        }
        Ok(
            match read_before(&connection, &element, &place, insertion).await {
                Ok(paste) => PasteReadback::Expected(Box::new(paste)),
                Err(reason) => PasteReadback::Unavailable(reason.to_owned()),
            },
        )
    }
}

/// Reads what the field at `place` holds there, for a paste of `insertion`;
/// otherwise says why readback could not show the paste.
async fn read_before(
    connection: &Connection,
    element: &ObservedElement,
    place: &FieldPlace,
    insertion: &str,
) -> Result<FocusedPaste, &'static str> {
    let field = text_proxy(connection, &element.key, TEXT)
        .await
        .ok_or(UNREADABLE)?;
    let stretch = Stretch::around(&field, (place.start, place.end), place.characters).await?;
    let read = async |stretch, within| -> Result<FocusedPaste, &'static str> {
        let selection = Some((place.start, place.end));
        let before = read_passage(
            connection,
            &element.key,
            stretch,
            place.characters,
            selection,
            within,
            0,
        )
        .await?;
        Ok(FocusedPaste {
            connection: connection.clone(),
            element: element.clone(),
            characters: place.characters,
            stretch,
            within,
            expected: Expected {
                before,
                insertion: insertion.to_owned(),
            },
        })
    };
    let read_within = async |stretch| {
        tokio::time::timeout(EMBEDDED_TIMEOUT, read(stretch, true))
            .await
            .unwrap_or(Err(UNREADABLE))
    };
    let mut paste = match read_within(stretch).await {
        Ok(paste) => paste,
        // Where what is embedded cannot be read, the field's own text can
        // still show a paste that goes into that.
        Err(_) => read(stretch, false).await?,
    };
    // An empty editor can show a hint beside its one empty paragraph.
    if place.characters <= FEW && as_read(&paste.expected.before.text).is_empty() {
        let whole = Stretch {
            before: 0,
            after: 0,
        };
        paste = read_within(whole).await.unwrap_or(paste);
    }
    if paste.expected.replaces_itself() {
        return Err(
            "the text equals the selection it replaces, so the field reads the same whether or not the paste arrives",
        );
    }
    Ok(paste)
}

/// How many paragraphs, and what an editor shows beside them, a field holds
/// at most where it may be an empty editor.
const FEW: i32 = 3;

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
    /// About how many characters the field holds once the paste has arrived.
    pub fn characters_expected(&self) -> usize {
        usize::try_from(self.characters).unwrap_or_default()
            + self.expected.before.text.chars().count()
            + self.expected.insertion.chars().count()
    }

    /// Confirms on the original element, while it still has focus, that the
    /// field holds what the paste should leave.
    pub async fn confirmed(&self) -> bool {
        if focus_held(&self.connection, &self.element).await != Some(true) {
            return false;
        }
        let Some(field) = text_proxy(&self.connection, &self.element.key, TEXT).await else {
            return false;
        };
        self.read_after(&field)
            .await
            .is_ok_and(|after| self.expected.arrived(&after))
    }

    async fn read_after(&self, field: &Proxy<'_>) -> Result<Passage, &'static str> {
        let characters: i32 = field
            .get_property("CharacterCount")
            .await
            .map_err(|_| UNREADABLE)?;
        // Each line pasted can come to be an element, and hold another.
        let lines = self.expected.insertion.lines().count();
        read_passage(
            &self.connection,
            &self.element.key,
            self.stretch,
            characters,
            None,
            self.within,
            2 * lines,
        )
        .await
    }
}

impl Expected {
    fn replaces_itself(&self) -> bool {
        self.before.edited(&self.insertion) == self.before.text
    }

    /// Whether a stretch that now reads as `after` shows that the paste
    /// arrived in it.
    fn arrived(&self, after: &Passage) -> bool {
        let Self { before, insertion } = self;
        let edited = before.edited(insertion);
        let at_caret = before.start == before.end;
        if !before.rich && !after.rich {
            // Rich text that was emptied holds a line break, which the text
            // takes the place of.
            let emptied = before.text == "\n" && at_caret && insertion != "\n";
            let after = unfilled(&after.text);
            return after == unfilled(&edited) || emptied && after == unfilled(insertion);
        }
        let (held, after) = (as_read(&before.text), as_read(&after.text));
        let shows = |expected: String| expected != held && after == expected;
        if shows(as_read(&edited)) {
            return true;
        }
        // A selection that takes in the break after a paragraph can be said to
        // end before it, and then the paragraph after joins what is pasted.
        let rest = before.text[before.end..].trim_start();
        if !at_caret
            && shows(as_read(
                &[&before.text[..before.start], insertion, rest].concat(),
            ))
        {
            return true;
        }
        // An empty editor or paragraph can show a hint of what to write there,
        // which reads as text to one side of the caret until some is entered.
        let insertion = as_read(insertion);
        let beside = |text: &str| as_read(text).is_empty();
        at_caret
            && (beside(&before.text[..before.start]) || beside(&before.text[before.end..]))
            && !insertion.is_empty()
            && insertion != held
            && after == insertion
    }
}

#[cfg(test)]
mod tests {
    use super::{Expected, Passage};

    /// A stretch whose selection, or caret, is between the bars of `marked`.
    fn passage(marked: &str, rich: bool) -> Passage {
        let parts: Vec<_> = marked.split('|').collect();
        let start = parts[0].len();
        Passage {
            text: parts.concat(),
            start,
            end: match parts[..] {
                [_, selected, _] => start + selected.len(),
                _ => start,
            },
            rich,
        }
    }

    fn arrived(before: &str, insertion: &str, after: &str, rich: (bool, bool)) -> bool {
        Expected {
            before: passage(before, rich.0),
            insertion: insertion.to_owned(),
        }
        .arrived(&passage(after, rich.1))
    }

    #[test]
    fn a_plain_field_shows_a_paste_only_by_holding_exactly_what_it_leaves() {
        let plain = |before, insertion, after| arrived(before, insertion, after, (false, false));
        assert!(plain("before |café| after", "λ", "before λ after"));
        assert!(plain("one|", "\n two", "one\n two"));
        for not_so in ["one", "one two", "one\ntwo", "\n two"] {
            assert!(!plain("one|", "\n two", not_so), "{not_so:?}");
        }
        // Firefox lists a filler after an emoji.
        assert!(plain("a😀\u{feff}|", "😀b", "a😀\u{feff}😀\u{feff}b"));
        // What is left of rich text that was emptied goes as text arrives.
        assert!(plain("|\n", "XY", "XY"));
        assert!(!plain("draft|", "XY", "XY"));
    }

    #[test]
    fn rich_text_shows_a_paste_however_its_paragraphs_are_parted() {
        let rich = |before, insertion, after| arrived(before, insertion, after, (true, true));
        assert!(rich("\ntw|o\n", "XY", "\ntwXYo\n"));
        // As Chrome lists the paragraphs a paste makes, and as Firefox does.
        let pasted = "P1\n\nP2\nP3";
        assert!(rich("\ntw|o\n", pasted, "\ntwP1\n\n\n\n\nP2\n\nP3o\n"));
        assert!(rich("\ntw|o\n", pasted, "\ntwP1\n\nP2\nP3o\n"));
        // Across two paragraphs, which become one.
        assert!(rich("\no|ne\n\nt|wo\n", "XY", "\noXYwo\n"));
        // And up to the start of the second, given as the end of the first.
        assert!(rich("\n|one|\n\ntwo\n", "XY", "\nXYtwo\n"));
        assert!(rich("\n|one|\n\ntwo\n", "XY", "\nXY\n\ntwo\n"));
        // Into a list, each of whose items Chrome gives a bullet.
        assert!(rich("\n• a|\n", "b\nc", "\n• ab\n\n• c\n"));
        assert!(rich("\na |\n", "b", "\na\u{a0}b\n"));
        for not_so in ["\ntwo\n", "\ntwXo\n", "\nXY\n", "\ntwXY\n", "\ntw XYo\n"] {
            assert!(!rich("\ntw|o\n", "XY", not_so), "{not_so:?}");
        }
        // Two paragraphs run together are not what was pasted.
        assert!(!rich("\n|\n", "P1\n\nP2", "\nP1 P2\n"));
        // Nothing tells that a space arrived.
        assert!(!rich("\na|\n", "\n", "\na\n"));
        // A plain field can become rich text by the paste.
        assert!(arrived("a|", "b\nc", "ab\nc\n", (false, true)));
    }

    #[test]
    fn a_hint_in_an_empty_editor_may_go_as_the_paste_arrives() {
        let rich = |before, insertion, after| arrived(before, insertion, after, (true, true));
        // Before the caret, as Firefox has it, and after it, as Chrome.
        assert!(rich("\nWrite here|\n\n", "XY", "\nXY\n"));
        assert!(rich("|\n\nWrite here\n\n\n", "XY", "\nXY\n"));
        assert!(rich("\nWrite here|\n\n", "XY", "\nWrite hereXY\n"));
        assert!(!rich("\nWrite| here\n", "XY", "\nXY\n"));
        assert!(!rich("\n|Write here|\n", "XY", "\nX\n"));
        // The text was there already.
        assert!(!rich("\nXY|\n", "XY", "\nXY\n"));
    }
}
