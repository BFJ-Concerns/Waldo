//! Niri session discovery and positively targeted compositor actions.

mod action;
mod convert;
mod error;
mod inspect;
mod ipc;
mod wayland_registry;

pub use action::{NiriActionExecutor, validate_action_shape};
pub use error::InspectionError;
pub use inspect::{
    ActiveKeyboardLayout, NiriInspector, NiriSnapshot, SessionInspector, UnavailableInspector,
    active_keyboard_layout, read_output_geometry,
};
