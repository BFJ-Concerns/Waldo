//! The text around a place in a field, read down through what is embedded
//! there. Rich text, as a mail or chat box holds, gives only a placeholder
//! for each paragraph, list or link in it, whose own text is the element's.

use std::pin::Pin;

use atspi_common::{ObjectRefOwned, Role};
use zbus::{Connection, Proxy};

use super::{
    ACCESSIBLE, HYPERLINK, HYPERTEXT, MAX_TEXT_CHARACTERS, ObjectKey, TEXT,
    focused_field::{EMBEDDED, UNREADABLE, read_range, text_proxy},
    object_key,
};

/// How many embedded elements are read around a place.
const MAX_EMBEDDED: usize = 256;
/// How far down embedded elements are read.
const MAX_DEPTH: usize = 32;

/// A stretch of a field's text and where in it the selection or the caret is.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Passage {
    /// The text, with a line break where a block embedded in it begins or
    /// ends.
    pub text: String,
    /// The selection's ends in bytes of `text`, equal at the caret.
    pub start: usize,
    pub end: usize,
    /// Whether anything is embedded in it.
    pub rich: bool,
}

impl Passage {
    /// The text once `insertion` replaces the selection.
    pub(crate) fn edited(&self, insertion: &str) -> String {
        [&self.text[..self.start], insertion, &self.text[self.end..]].concat()
    }
}

/// The stretch of a field an edit is looked for in, as the lengths of what
/// lies either side of it. An edit leaves both as they were.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Stretch {
    pub before: i32,
    pub after: i32,
}

impl Stretch {
    /// The stretch around the selection from `start` to `end` of a field of
    /// `characters`: the text either side up to the next thing embedded or
    /// as far as an observation shows of a text, and what is embedded right
    /// after it. A caret inside that is given its place, and so is the end of
    /// a selection that takes in only the break before it.
    pub(crate) async fn around(
        field: &Proxy<'_>,
        (start, end): (i32, i32),
        characters: i32,
    ) -> Result<Self, &'static str> {
        let limit = MAX_TEXT_CHARACTERS as i32;
        let left = read_range(field, (start - limit).max(0), start).await?;
        let until = end.saturating_add(limit).min(characters);
        let right = read_range(field, end, until).await?;
        let is_text = |character: &char| *character != EMBEDDED;
        let left = left.chars().rev().take_while(is_text).count() as i32;
        let right = if right.starts_with(EMBEDDED) {
            1
        } else {
            right.chars().take_while(is_text).count() as i32
        };
        Ok(Self {
            before: start - left,
            after: characters - end - right,
        })
    }
}

/// What is looked for in an element as its text is read.
#[derive(Clone, Copy, PartialEq)]
enum Sought {
    Caret,
    /// The selection's first end, its last, or both.
    Selection {
        first: bool,
        last: bool,
    },
    Nothing,
}

/// Where the ends of the selection are in an element's own text, in
/// characters, as far as they are in it.
#[derive(Clone, Copy, Default)]
struct Ends {
    first: Option<i32>,
    last: Option<i32>,
}

/// Reads the text of `field`, one of `characters`, in `stretch`, with the
/// place of its `selection`. What is embedded is read down to its own text
/// where `within` says so, and otherwise left as the placeholder it is.
/// `more` is how many embedded elements may be read beyond those of an
/// ordinary passage.
pub(crate) async fn read_passage(
    connection: &Connection,
    field: &ObjectKey,
    stretch: Stretch,
    characters: i32,
    selection: Option<(i32, i32)>,
    within: bool,
    more: usize,
) -> Result<Passage, &'static str> {
    let until = characters.saturating_sub(stretch.after);
    if until < stretch.before {
        return Err("the field holds less than was around the place");
    }
    let mut reading = Reading {
        connection,
        within,
        left: MAX_EMBEDDED + more,
        passage: Passage::default(),
    };
    let sought = match selection {
        None => Sought::Nothing,
        Some((start, end)) if start == end => Sought::Caret,
        Some(_) => Sought::Selection {
            first: true,
            last: true,
        },
    };
    let ends = Ends {
        first: selection.map(|(start, _)| start),
        last: selection.map(|(_, end)| end),
    };
    reading
        .element(field, stretch.before, until, sought, ends, MAX_DEPTH)
        .await?;
    Ok(reading.passage)
}

struct Reading<'a> {
    connection: &'a Connection,
    within: bool,
    /// How many more embedded elements may be read.
    left: usize,
    passage: Passage,
}

impl Reading<'_> {
    /// Appends the text of `key` from `from` to `until`, marking `ends`.
    fn element<'b>(
        &'b mut self,
        key: &'b ObjectKey,
        from: i32,
        until: i32,
        sought: Sought,
        mut ends: Ends,
        depth: usize,
    ) -> Pin<Box<dyn Future<Output = Result<(), &'static str>> + Send + 'b>> {
        Box::pin(async move {
            let text = text_proxy(self.connection, key, TEXT)
                .await
                .ok_or(UNREADABLE)?;
            let own = read_range(&text, from, until).await?;
            let mut links = 0;
            // Chromium counts otherwise than its text does where it is asked
            // which of the things embedded is at an offset.
            if self.within && from > 0 && own.contains(EMBEDDED) {
                let earlier = read_range(&text, 0, from).await?;
                links = earlier.matches(EMBEDDED).count() as i32;
            }
            for (character, at) in own.chars().zip(from..) {
                self.mark(ends, at);
                if character != EMBEDDED {
                    self.passage.text.push(character);
                    continue;
                }
                self.passage.rich = true;
                if !self.within {
                    self.passage.text.push(EMBEDDED);
                    continue;
                }
                // A caret inside what is embedded is given its place, and a
                // selection that ends inside it takes in the whole of it.
                let inside = match sought {
                    Sought::Caret if ends.first == Some(at) => Sought::Caret,
                    Sought::Selection { .. } => Sought::Selection {
                        first: ends.first == Some(at),
                        last: ends.last == Some(at + 1),
                    },
                    _ => Sought::Nothing,
                };
                let child = self.linked(key, links).await?;
                links += 1;
                if self.embedded(&child, inside, depth).await? {
                    // The end found inside stands, and not the one after it.
                    ends.last = None;
                }
            }
            self.mark(ends, until);
            Ok(())
        })
    }

    /// Notes that what has been read reaches the offset `at`.
    fn mark(&mut self, ends: Ends, at: i32) {
        let here = self.passage.text.len();
        if ends.first == Some(at) {
            self.passage.start = here;
        }
        if ends.last == Some(at) {
            self.passage.end = here;
        }
    }

    /// Appends what the embedded element `key` holds, or its placeholder
    /// where it holds no text, as an image does not. Returns whether the last
    /// end of a selection was found inside it. An end that was not stays
    /// where the text that holds the element puts it: the first before the
    /// element, and the last after it.
    async fn embedded(
        &mut self,
        key: &ObjectKey,
        sought: Sought,
        depth: usize,
    ) -> Result<bool, &'static str> {
        const TOO_MUCH: &str = "more is embedded in the text around the place than is read";
        self.left = self.left.checked_sub(1).ok_or(TOO_MUCH)?;
        let depth = depth.checked_sub(1).ok_or(TOO_MUCH)?;
        let text = text_proxy(self.connection, key, TEXT)
            .await
            .ok_or(UNREADABLE)?;
        let Ok(characters) = text.get_property::<i32>("CharacterCount").await else {
            self.passage.text.push(EMBEDDED);
            return Ok(false);
        };
        let accessible = text_proxy(self.connection, key, ACCESSIBLE)
            .await
            .ok_or(UNREADABLE)?;
        let role: Role = accessible
            .call("GetRole", &())
            .await
            .map_err(|_| UNREADABLE)?;
        let inline = role == Role::Link;
        let ends = ends_within(&text, sought, characters).await?;
        if !inline {
            self.passage.text.push('\n');
        }
        self.element(key, 0, characters, sought, ends, depth)
            .await?;
        if !inline {
            self.passage.text.push('\n');
        }
        Ok(sought != Sought::Caret && ends.last.is_some())
    }

    /// The element embedded in `key` at `index` among those that are.
    async fn linked(&self, key: &ObjectKey, index: i32) -> Result<ObjectKey, &'static str> {
        let link: ObjectRefOwned = text_proxy(self.connection, key, HYPERTEXT)
            .await
            .ok_or(UNREADABLE)?
            .call("GetLink", &(index,))
            .await
            .map_err(|_| UNREADABLE)?;
        let link = object_key(&link).ok_or(UNREADABLE)?;
        let element: ObjectRefOwned = text_proxy(self.connection, &link, HYPERLINK)
            .await
            .ok_or(UNREADABLE)?
            .call("GetObject", &(0_i32,))
            .await
            .map_err(|_| UNREADABLE)?;
        object_key(&element).ok_or(UNREADABLE)
    }
}

/// Where an embedded element of `characters` says that what is `sought` in it
/// is.
async fn ends_within(
    text: &Proxy<'_>,
    sought: Sought,
    characters: i32,
) -> Result<Ends, &'static str> {
    let (first, last) = match sought {
        Sought::Nothing => return Ok(Ends::default()),
        Sought::Caret => (true, true),
        Sought::Selection { first, last } => (first, last),
    };
    if !first && !last {
        return Ok(Ends::default());
    }
    if sought != Sought::Caret {
        let selections: i32 = text
            .call("GetNSelections", &())
            .await
            .map_err(|_| UNREADABLE)?;
        if selections > 0 {
            let (start, end): (i32, i32) = text
                .call("GetSelection", &(0_i32,))
                .await
                .map_err(|_| UNREADABLE)?;
            return Ok(Ends {
                first: first.then_some(start),
                last: last.then_some(end),
            });
        }
    }
    // An element that does not hold the caret answers with -1.
    let caret: i32 = text
        .get_property("CaretOffset")
        .await
        .map_err(|_| UNREADABLE)?;
    let caret = (0..=characters).contains(&caret).then_some(caret);
    if sought == Sought::Caret {
        return Ok(Ends {
            first: caret,
            last: caret,
        });
    }
    // Nothing in an element is selected where the selection begins at its very
    // end or ends at its very start, which its caret alone can show.
    Ok(Ends {
        first: caret.filter(|caret| first && *caret == characters),
        last: caret.filter(|caret| last && *caret == 0),
    })
}

/// `text` with each run of spaces and breaks as one line break where it holds
/// one, and otherwise as one space, with none at either end, and without the
/// bullet of a list's item. Editors differ on how many elements and breaks
/// they part two paragraphs with, and on which spaces they keep as they were,
/// and a line pasted into a list can become an item of it.
pub(crate) fn as_read(text: &str) -> String {
    let mut read = String::with_capacity(text.len());
    let mut gap = Some('\n');
    for character in text.chars().filter(|character| !is_filler(*character)) {
        let bullet = gap == Some('\n') && matches!(character, '•' | '◦' | '▪');
        if matches!(character, '\n' | '\r' | '\u{2028}' | '\u{2029}') {
            gap = Some('\n');
        } else if character.is_whitespace() || bullet {
            gap = gap.or(Some(' '));
        } else {
            read.extend(gap.take().filter(|_| !read.is_empty()));
            read.push(character);
        }
    }
    read
}

/// `text` without the filler Firefox lists after a character that takes two
/// units of UTF-16, as most emoji do.
pub(crate) fn unfilled(text: &str) -> String {
    let mut previous = '\0';
    text.chars()
        .filter(|character| {
            let filler = *character == '\u{feff}' && previous > '\u{ffff}';
            previous = *character;
            !filler
        })
        .collect()
}

/// Whether `character` takes no room on the screen. Editors put these where
/// nothing else would hold the caret.
fn is_filler(character: char) -> bool {
    matches!(character, '\u{200b}' | '\u{2060}' | '\u{feff}')
}
