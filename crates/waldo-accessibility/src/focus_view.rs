//! What a window shows of its keyboard focus: which element has it, and
//! where text entered there would go. Two views, one from before some input
//! and one from after it, show whether the application has handled it.

use atspi_common::{Interface, InterfaceSet, Role, State};

use waldo_controller::ExecutionToken;
use waldo_protocol::{ElementHandle, LogicalPoint, LogicalRect, ProtocolError, WindowState};

use super::{
    ACCESSIBLE, AccessibilityBackend, NoFocus, ObservedElement, OrGone, PAGE_UNLISTED, ReadError,
    TEXT,
    browser_focus::{BrowserFocus, browser_focus, upward},
    bus::Bus,
    optional, optional_property, proxy, read_extents, read_focus_node, read_states, required,
    screen_offset, translated,
};

/// Where the focus of a window is, as its application shows it.
#[derive(Clone, Debug, PartialEq)]
pub enum FocusView {
    /// The window does not show which element has focus, for the reason
    /// given: it lists no elements, or too many to be searched.
    Unseen(String),
    /// The window has yet to show it, for the reason given: a browser that has
    /// not listed its page, say.
    Pending(String),
    /// None of the elements it lists has focus.
    Nowhere,
    On(FocusedElement),
}

#[derive(Clone, Debug, PartialEq)]
pub struct FocusedElement {
    pub handle: ElementHandle,
    /// Whether text sent to the element is entered as text: an editable
    /// field, or a terminal.
    pub takes_text: bool,
    /// `None` where the element gives no text to read.
    pub place: Option<TextPlace>,
    /// Whether it is a control of a browser itself, such as its address bar,
    /// and not of a page.
    pub browser_control: bool,
}

/// Where text entered into an element would go, in characters.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TextPlace {
    /// How many characters the element holds.
    pub characters: i32,
    pub caret: i32,
    /// The ends of the selection, equal where nothing is selected.
    pub selection: (i32, i32),
}

impl AccessibilityBackend {
    /// Where the focus of `window`, the focused Niri window, is now.
    /// `known`, the element last seen with it, is asked first, which spares
    /// a search of the window while the focus stays. `desktop_windows` is
    /// every window Niri lists. An application that does not answer is an
    /// error, and so is `cancellation` being cancelled.
    pub fn focus_view(
        &self,
        window: &WindowState,
        desktop_windows: &[WindowState],
        known: Option<&ElementHandle>,
        cancellation: &ExecutionToken,
    ) -> Result<FocusView, ProtocolError> {
        let connection = self.connection()?;
        let cancelled = || cancellation.is_cancelled();
        let bus = Bus::cancellable(&connection, &cancelled);
        if let Some(known) = known
            && let Some(view) = self.view_from(&bus, known)?
        {
            return Ok(view);
        }
        match self.search_focus(window, desktop_windows, cancellation)? {
            // Focus that left the element between the two reads is moving.
            Ok((found, browser_control)) => Ok(self
                .read_focused(&bus, &found, browser_control)?
                .map_or(FocusView::Nowhere, FocusView::On)),
            Err(NoFocus::Nowhere) => Ok(FocusView::Nowhere),
            Err(NoFocus::Unseen(reason)) => Ok(FocusView::Unseen(reason)),
            Err(NoFocus::Pending(reason)) => Ok(FocusView::Pending(reason)),
        }
    }

    /// The focus as it is found from `known`, the element last seen with it:
    /// still there, or elsewhere in the same browser window. `None` where
    /// the window has to be searched.
    fn view_from(
        &self,
        bus: &Bus<'_>,
        known: &ElementHandle,
    ) -> Result<Option<FocusView>, ProtocolError> {
        let Some(observed) = self.issued(known)? else {
            return Ok(None);
        };
        let root = &observed.window_root;
        // An element of a page says that it has the focus while the address
        // bar has it.
        let focus = match browser_focus(bus, root).or_gone()? {
            None => return Ok(None),
            Some(None) => {
                return Ok(self.read_focused(bus, known, false)?.map(FocusView::On));
            }
            Some(Some(focus)) => focus,
        };
        let browser_control = matches!(focus, BrowserFocus::OnControl(_));
        let key = match focus {
            BrowserFocus::OnControl(key) | BrowserFocus::InPage(key) | BrowserFocus::Page(key) => {
                key
            }
            BrowserFocus::Nowhere => return Ok(Some(FocusView::Nowhere)),
            BrowserFocus::PageUnlisted => {
                return Ok(Some(FocusView::Pending(PAGE_UNLISTED.to_owned())));
            }
        };
        let Some(node) = read_focus_node(bus, &key).or_gone()? else {
            return Ok(Some(FocusView::Nowhere));
        };
        let handle = self.state()?.registry.handle_for(
            key,
            root.clone(),
            &observed.window,
            node.accessible_id,
        );
        Ok(Some(
            self.read_focused(bus, &handle, browser_control)?
                .map_or(FocusView::Nowhere, FocusView::On),
        ))
    }

    /// Whether `element` lies under `point` on the screen, given where its
    /// window is there. Where the application's own measure of its window
    /// cannot be related to that, nothing shows that it does.
    pub fn element_under(
        &self,
        element: &ElementHandle,
        window_bounds: LogicalRect,
        point: LogicalPoint,
        cancellation: &ExecutionToken,
    ) -> Result<bool, ProtocolError> {
        let Some(observed) = self.issued(element)? else {
            return Ok(false);
        };
        let connection = self.connection()?;
        let cancelled = || cancellation.is_cancelled();
        let bus = Bus::cancellable(&connection, &cancelled);
        let bounds = read_extents(&bus, &observed.key).or_gone()?;
        let Some(offset) = window_offset(&bus, &observed, window_bounds)
            .or_gone()?
            .flatten()
        else {
            return Ok(false);
        };
        Ok(bounds
            .flatten()
            .map(|bounds| translated(bounds, offset))
            .is_some_and(|bounds| {
                (bounds.origin.x..bounds.origin.x + bounds.width).contains(&point.x)
                    && (bounds.origin.y..bounds.origin.y + bounds.height).contains(&point.y)
            }))
    }

    fn issued(&self, element: &ElementHandle) -> Result<Option<ObservedElement>, ProtocolError> {
        Ok(self.state()?.registry.handles.get(element).cloned())
    }

    /// `element` as it is now, where it still has focus.
    fn read_focused(
        &self,
        bus: &Bus<'_>,
        element: &ElementHandle,
        browser_control: bool,
    ) -> Result<Option<FocusedElement>, ProtocolError> {
        let Some(observed) = self.issued(element)? else {
            return Ok(None);
        };
        let read = read_focused_element(bus, &observed).or_gone()?;
        Ok(read.flatten().map(|(takes_text, place)| FocusedElement {
            handle: element.clone(),
            takes_text,
            place,
            browser_control,
        }))
    }
}

/// How far the extents of the window's elements must move to land on the
/// screen, given where the window is there. Chromium's extents of a window
/// take in the shadow it draws around it, so there the outermost element of
/// the window's own size stands for the window. One in a page does not, as a
/// page scrolls.
fn window_offset(
    bus: &Bus<'_>,
    observed: &ObservedElement,
    window: LogicalRect,
) -> Result<Option<LogicalPoint>, ReadError> {
    let root = read_extents(bus, &observed.window_root)?;
    if let Some(offset) = screen_offset(root, window) {
        return Ok(Some(offset));
    }
    for (key, role) in upward(bus, &observed.window_root, &observed.key)?
        .iter()
        .rev()
    {
        if *role == Role::DocumentWeb {
            break;
        }
        if let Some(offset) = screen_offset(read_extents(bus, key)?, window) {
            return Ok(Some(offset));
        }
    }
    Ok(None)
}

fn read_focused_element(
    bus: &Bus<'_>,
    observed: &ObservedElement,
) -> Result<Option<(bool, Option<TextPlace>)>, ReadError> {
    let accessible = proxy(bus, &observed.key, ACCESSIBLE)?;
    let states = read_states(&accessible)?;
    if !states.contains(State::Focused) {
        return Ok(None);
    }
    let takes_text = states.contains(State::Editable)
        || optional::<Role>(
            &accessible,
            accessible.call("GetRole", &()),
            "read the focused element's role",
        )? == Some(Role::Terminal);
    let interfaces: InterfaceSet = required(
        &accessible,
        accessible.call("GetInterfaces", &()),
        "read the focused element's interfaces",
    )?;
    let place = if interfaces.contains(Interface::Text) {
        read_place(bus, observed)?
    } else {
        None
    };
    Ok(Some((takes_text, place)))
}

fn read_place(bus: &Bus<'_>, observed: &ObservedElement) -> Result<Option<TextPlace>, ReadError> {
    let text = proxy(bus, &observed.key, TEXT)?;
    let operation = "read the focused element's caret";
    let characters: Option<i32> =
        optional_property(&text, text.get_property("CharacterCount"), operation)?;
    let caret: Option<i32> = optional_property(&text, text.get_property("CaretOffset"), operation)?;
    let (Some(characters), Some(caret)) = (characters, caret) else {
        return Ok(None);
    };
    let selections: Option<i32> = optional(&text, text.call("GetNSelections", &()), operation)?;
    let selection = if selections.unwrap_or(0) > 0 {
        optional(&text, text.call("GetSelection", &(0_i32,)), operation)?
    } else {
        None
    };
    Ok(Some(TextPlace {
        characters,
        caret,
        selection: selection.unwrap_or((caret, caret)),
    }))
}
