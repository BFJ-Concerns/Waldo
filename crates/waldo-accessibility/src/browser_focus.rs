//! Which element has the keyboard focus in a browser's window.
//!
//! A page in Chromium keeps its own focused element marked while the address
//! bar, or another part of the browser, has the keyboard, so several elements
//! of one window can say that they have focus. The browser finds them itself in
//! one call, where a walk of the window would need one for each element of the
//! page.

use std::{cmp::Reverse, collections::HashMap};

use atspi_common::{
    Interface, MatchType, ObjectMatchRule, ObjectRefOwned, Role, SortOrder, State,
    object_match::ObjectMatchRuleBuilder,
};

use crate::{
    ACCESSIBLE, CHROMIUM, GECKO, ObjectKey, ReadError, bus::Bus, choice::parent_of, list_page,
    object_key, optional, proxy, required, toolkit,
};

const COLLECTION: &str = "org.a11y.atspi.Collection";
/// How many elements are read on the way from one up to its window.
const MAX_DEPTH: usize = 512;

/// Where the focus of a browser's window is.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum BrowserFocus {
    On(ObjectKey),
    /// Nothing in the window has it.
    Nowhere,
    /// The browser has yet to list the window's page, which may have it.
    PageUnlisted,
}

/// Where the focus is in the window at `root`, or `None` where its application
/// is no browser and no Electron application.
pub(crate) fn browser_focus(
    bus: &Bus<'_>,
    root: &ObjectKey,
) -> Result<Option<BrowserFocus>, ReadError> {
    match toolkit(bus, root)?.as_deref() {
        Some(CHROMIUM) => list_page(bus, root)?,
        Some(GECKO) => {}
        _ => return Ok(None),
    }
    let marked = matching(
        bus,
        root,
        criteria().states([State::Focused], MatchType::All),
    )?;
    let Some(mut marked) = marked else {
        return Ok(None);
    };
    if marked.len() > 1 {
        let mut placed = Vec::new();
        for key in marked {
            match upward(bus, root, &key) {
                Ok(held) => {
                    let in_page = held.iter().any(|(_, role)| *role == Role::DocumentWeb);
                    placed.push((in_page, Reverse(held.len()), key));
                }
                Err(ReadError::Gone) => {}
                Err(error) => return Err(error),
            }
        }
        // The browser's own controls give up the focus when a page takes it.
        // A page within a page has it where both are marked.
        placed.sort_by_key(|(in_page, depth, _)| (*in_page, *depth));
        marked = placed.into_iter().map(|(_, _, key)| key).collect();
    }
    if let Some(key) = marked.into_iter().next() {
        return Ok(Some(BrowserFocus::On(key)));
    }
    let pages = matching(
        bus,
        root,
        criteria().roles(&[Role::DocumentWeb], MatchType::All),
    )?;
    Ok(Some(if pages.is_none_or(|pages| pages.is_empty()) {
        BrowserFocus::PageUnlisted
    } else {
        BrowserFocus::Nowhere
    }))
}

/// Criteria that every element meets.
fn criteria() -> ObjectMatchRuleBuilder {
    ObjectMatchRule::builder()
        .states::<[State; 0]>([], MatchType::All)
        .attributes(HashMap::new(), MatchType::All)
        .roles(&[], MatchType::All)
        .interfaces::<[Interface; 0]>([], MatchType::All)
}

/// The elements of the window at `root` that meet `criteria`, or `None` where
/// its application does not look for them itself.
fn matching(
    bus: &Bus<'_>,
    root: &ObjectKey,
    criteria: ObjectMatchRuleBuilder,
) -> Result<Option<Vec<ObjectKey>>, ReadError> {
    const ALL: i32 = 0;
    let window = proxy(bus, root, COLLECTION)?;
    let found: Option<Vec<ObjectRefOwned>> = optional(
        &window,
        window.call(
            "GetMatches",
            &(criteria.build(), SortOrder::Canonical, ALL, true),
        ),
        "find the window's focused elements",
    )?;
    Ok(found.map(|found| found.iter().filter_map(object_key).collect()))
}

/// The element at `key` and all that holds it, up to the window at `root`,
/// each with its role.
pub(crate) fn upward(
    bus: &Bus<'_>,
    root: &ObjectKey,
    key: &ObjectKey,
) -> Result<Vec<(ObjectKey, Role)>, ReadError> {
    let mut held = Vec::new();
    let mut next = Some(key.clone());
    while let Some(key) = next.take()
        && held.len() < MAX_DEPTH
    {
        let accessible = proxy(bus, &key, ACCESSIBLE)?;
        let role: Role = required(
            &accessible,
            accessible.call("GetRole", &()),
            "read the role of the focused element or of what holds it",
        )?;
        if key != *root {
            next = parent_of(&accessible)?;
        }
        drop(accessible);
        held.push((key, role));
    }
    Ok(held)
}
