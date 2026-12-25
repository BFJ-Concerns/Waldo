//! Which element has the keyboard focus in a browser's window.
//!
//! A page in Chromium keeps its own focused element marked while the address
//! bar, or another part of the browser, has the keyboard, so several elements
//! of one window can say that they have focus. The browser finds them itself in
//! one call, where a walk of the window would need one for each element of the
//! page.

use std::collections::HashMap;

use atspi_common::{
    Interface, MatchType, ObjectMatchRule, ObjectRefOwned, Role, SortOrder, State,
    object_match::ObjectMatchRuleBuilder,
};

use crate::{
    ACCESSIBLE, CHROMIUM, GECKO, ObjectKey, ReadError, bus::Bus, choice::parent_of, list_page,
    object_key, optional, optional_property, proxy, required, toolkit,
};

const COLLECTION: &str = "org.a11y.atspi.Collection";
/// How many elements are read on the way from one up to its window.
const MAX_DEPTH: usize = 512;

/// Where the focus of a browser's window is.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum BrowserFocus {
    /// A control of the browser itself, such as its address bar.
    OnControl(ObjectKey),
    /// An element of a page.
    InPage(ObjectKey),
    /// A page or a frame of one, and nothing in it. Chromium says so for a
    /// moment of a page it is only now listing, too.
    Page(ObjectKey),
    /// Nothing in the window has it.
    Nowhere,
    /// The browser has yet to list what the window's page holds, any of which
    /// may have it.
    PageUnlisted,
}

impl BrowserFocus {
    pub(crate) fn key(&self) -> Option<&ObjectKey> {
        match self {
            Self::OnControl(key) | Self::InPage(key) | Self::Page(key) => Some(key),
            Self::Nowhere | Self::PageUnlisted => None,
        }
    }
}

/// An element that says it has the focus, with its role and the roles of all
/// that holds it.
type Marked = (ObjectKey, Vec<Role>);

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
    let Some(marked) = marked else {
        return Ok(None);
    };
    let mut replaced = false;
    let (mut control, mut in_page): (Option<Marked>, Option<Marked>) = (None, None);
    for key in marked {
        let held = match upward(bus, root, &key) {
            Ok(held) if held.last().is_some_and(|(top, _)| top == root) => held,
            // Chromium puts another page in the place of the one it marked as
            // it lists what the page holds.
            Ok(_) | Err(ReadError::Gone) => {
                replaced = true;
                continue;
            }
            Err(error) => return Err(error),
        };
        let roles: Vec<Role> = held.into_iter().map(|(_, role)| role).collect();
        let deepest = if roles.contains(&Role::DocumentWeb) {
            &mut in_page
        } else {
            &mut control
        };
        // One within another has it where both are marked, as in a page
        // within a page.
        if deepest
            .as_ref()
            .is_none_or(|(_, held)| roles.len() > held.len())
        {
            *deepest = Some((key, roles));
        }
    }
    // The browser's own controls give up the focus when a page takes it.
    if let Some((key, _)) = control {
        return Ok(Some(BrowserFocus::OnControl(key)));
    }
    if let Some((key, roles)) = in_page {
        // Chromium marks a page before it lists what the page holds.
        let pages = roles.iter().filter(|role| **role == Role::DocumentWeb);
        let outermost = roles[0] == Role::DocumentWeb && pages.count() == 1;
        return Ok(Some(if outermost && !has_children(bus, &key)? {
            BrowserFocus::PageUnlisted
        } else if matches!(roles[0], Role::DocumentWeb | Role::InternalFrame) {
            BrowserFocus::Page(key)
        } else {
            BrowserFocus::InPage(key)
        }));
    }
    if replaced {
        return Ok(Some(BrowserFocus::PageUnlisted));
    }
    let pages = matching(
        bus,
        root,
        criteria().roles(&[Role::DocumentWeb], MatchType::All),
    )?;
    for page in pages.iter().flatten() {
        match has_children(bus, page) {
            Ok(false) | Err(ReadError::Gone) => {}
            Ok(true) => return Ok(Some(BrowserFocus::Nowhere)),
            Err(error) => return Err(error),
        }
    }
    Ok(Some(BrowserFocus::PageUnlisted))
}

fn has_children(bus: &Bus<'_>, key: &ObjectKey) -> Result<bool, ReadError> {
    let accessible = proxy(bus, key, ACCESSIBLE)?;
    let children: Option<i32> = optional_property(
        &accessible,
        accessible.get_property("ChildCount"),
        "read how many elements a page holds",
    )?;
    Ok(children.is_some_and(|children| children > 0))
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
