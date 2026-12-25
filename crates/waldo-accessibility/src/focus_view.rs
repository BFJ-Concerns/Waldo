//! What a window shows of its keyboard focus: which element has it, and
//! where text entered there would go. Two views, one from before some input
//! and one from after it, show whether the application has handled it.

use atspi_common::{Interface, InterfaceSet, Role, State};

use waldo_controller::ExecutionToken;
use waldo_protocol::{ElementHandle, LogicalPoint, LogicalRect, ProtocolError, WindowState};

use super::{
    ACCESSIBLE, AccessibilityBackend, NoFocus, ObservedElement, OrGone, ReadError, TEXT, Unshown,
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
    /// The window has yet to show it, and first what this names.
    Pending(Unshown),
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
            Err(NoFocus::Pending(unshown)) => Ok(FocusView::Pending(unshown)),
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
                return Ok(Some(FocusView::Pending(Unshown::Page)));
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
        let Some(offsets) = window_offsets(&bus, &observed, window_bounds)
            .or_gone()?
            .flatten()
        else {
            return Ok(false);
        };
        Ok(bounds.flatten().is_some_and(|bounds| {
            offsets.iter().all(|offset| {
                let bounds = translated(bounds, *offset);
                (bounds.origin.x..bounds.origin.x + bounds.width).contains(&point.x)
                    && (bounds.origin.y..bounds.origin.y + bounds.height).contains(&point.y)
            })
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
/// page scrolls. Where a frame round the window is all that its extents leave
/// out, the two offsets are the least and the most it can come to.
fn window_offsets(
    bus: &Bus<'_>,
    observed: &ObservedElement,
    window: LogicalRect,
) -> Result<Option<[LogicalPoint; 2]>, ReadError> {
    let root = read_extents(bus, &observed.window_root)?;
    if let Some(offset) = screen_offset(root, window) {
        return Ok(Some([offset; 2]));
    }
    if let Some(offsets) = root.and_then(|root| offsets_in_frame(root, window)) {
        return Ok(Some(offsets));
    }
    for (key, role) in upward(bus, &observed.window_root, &observed.key)?
        .iter()
        .rev()
    {
        if *role == Role::DocumentWeb {
            break;
        }
        if let Some(offset) = screen_offset(read_extents(bus, key)?, window) {
            return Ok(Some([offset; 2]));
        }
    }
    Ok(None)
}

/// The most that a frame with a title bar adds to a window's width and
/// height, in logical pixels.
const FRAME: (f64, f64) = (32.0, 64.0);

/// The least and the most that the extents of a window's elements must move
/// to land on the screen, where `root`, their window, is smaller than the
/// window on the screen by a frame. Qt draws one with a title bar round its
/// Wayland windows, and the X11 bridge draws a title bar over the windows it
/// shows, and neither is in the extents. The title bar is on top, and the
/// frame is no wider below than at both sides together.
fn offsets_in_frame(root: LogicalRect, window: LogicalRect) -> Option<[LogicalPoint; 2]> {
    let sides = window.width - root.width;
    let ends = window.height - root.height;
    if !(0.0..=FRAME.0).contains(&sides) || !(sides..=FRAME.1).contains(&ends) {
        return None;
    }
    let offset = |x: f64, y: f64| LogicalPoint {
        x: window.origin.x - root.origin.x + x,
        y: window.origin.y - root.origin.y + y,
    };
    Some([offset(0.0, ends - sides), offset(sides, ends)])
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

#[cfg(test)]
mod tests {
    use super::*;

    fn bounds(x: f64, y: f64, width: f64, height: f64) -> LogicalRect {
        LogicalRect {
            origin: LogicalPoint { x, y },
            width,
            height,
        }
    }

    #[test]
    fn a_frame_the_extents_leave_out_is_allowed_for_at_its_least_and_its_most() {
        let window = bounds(192.0, 135.0, 1440.0, 810.0);
        let at = |x, y| LogicalPoint { x, y };
        // As the X11 bridge draws it, a title bar alone; and as Qt does, with
        // three pixels at each side and below.
        for (root, offsets) in [
            (
                bounds(0.0, 0.0, 1440.0, 785.0),
                Some([at(192.0, 160.0), at(192.0, 160.0)]),
            ),
            (
                bounds(0.0, 0.0, 1434.0, 777.0),
                Some([at(192.0, 162.0), at(198.0, 168.0)]),
            ),
            // The surface of a window with its shadow, a window that has yet
            // to be drawn at its new size, and one with more beside it than
            // above.
            (bounds(0.0, 0.0, 1484.0, 854.0), None),
            (bounds(0.0, 0.0, 720.0, 777.0), None),
            (bounds(0.0, 0.0, 1420.0, 800.0), None),
        ] {
            assert_eq!(offsets_in_frame(root, window), offsets, "{root:?}");
        }
    }
}
