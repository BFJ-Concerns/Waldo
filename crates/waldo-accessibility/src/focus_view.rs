//! What a window shows of its keyboard focus: which element has it, and
//! where text entered there would go. Two views, one from before some input
//! and one from after it, show whether the application has handled it.

use atspi_common::{Interface, InterfaceSet, Role, State};

use waldo_controller::ExecutionToken;
use waldo_protocol::{ElementHandle, LogicalPoint, LogicalRect, ProtocolError, WindowState};

use super::{
    ACCESSIBLE, AccessibilityBackend, NoFocus, ObservedElement, OrGone, ReadError, TEXT, bus::Bus,
    optional, optional_property, proxy, read_extents, read_states, required, screen_offset,
    translated,
};

/// Where the focus of a window is, as its application shows it.
#[derive(Clone, Debug, PartialEq)]
pub enum FocusView {
    /// The window does not show which element has focus, for the reason
    /// given: it lists no elements, or too many to be searched.
    Unseen(String),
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
            && let Some(focused) = self.read_focused(&bus, known)?
        {
            return Ok(FocusView::On(focused));
        }
        match self.search_focus(window, desktop_windows, cancellation)? {
            // Focus that left the element between the two reads is moving.
            Ok(found) => Ok(self
                .read_focused(&bus, &found)?
                .map_or(FocusView::Nowhere, FocusView::On)),
            Err(NoFocus::Nowhere) => Ok(FocusView::Nowhere),
            Err(NoFocus::Unseen(reason)) => Ok(FocusView::Unseen(reason)),
        }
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
        let root = read_extents(&bus, &observed.window_root).or_gone()?;
        let bounds = read_extents(&bus, &observed.key).or_gone()?;
        let Some(offset) = screen_offset(root.flatten(), window_bounds) else {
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
        let state = self.state.lock().map_err(|_| {
            ProtocolError::backend_failure(
                "accessibility handle registry is poisoned".to_owned(),
                false,
            )
        })?;
        Ok(state.registry.handles.get(element).cloned())
    }

    /// `element` as it is now, where it still has focus.
    fn read_focused(
        &self,
        bus: &Bus<'_>,
        element: &ElementHandle,
    ) -> Result<Option<FocusedElement>, ProtocolError> {
        let Some(observed) = self.issued(element)? else {
            return Ok(None);
        };
        let read = read_focused_element(bus, &observed).or_gone()?;
        Ok(read.flatten().map(|(takes_text, place)| FocusedElement {
            handle: element.clone(),
            takes_text,
            place,
        }))
    }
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
