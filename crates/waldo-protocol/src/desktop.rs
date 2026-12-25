use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{ConnectionId, DesktopId, DrivingSessionId};

/// Which desktop.
// Observe, Query and Handover carry one as an optional `desktop` field. Act
// carries none: a batch runs on the desktop its cited observation was taken
// on, so the two cannot disagree.
#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum DesktopSelector {
    /// Start a private desktop of your own, or return the one you have already.
    /// Send it once, and name the desktop as `existing` afterwards: sent again,
    /// it can start another, empty one.
    // Where the caller is one connection, later requests that select it find
    // it as it was left; where each request is a caller of its own, as under
    // MCP 2026-07-28, each starts a new desktop.
    Private {},
    /// The user's own screen, which needs their permission.
    Live {},
    /// A desktop that is running, by the `desktop_id` a result gave.
    // Never stands a desktop up: an identifier the controller no longer serves
    // is refused as `unknown_desktop`.
    Existing { desktop_id: DesktopId },
}

/// Whether a desktop is the operator's or one Waldo runs beside it.
#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DesktopKind {
    /// The operator's own Niri session, which Waldo neither starts nor ends.
    Live,
    /// A desktop Waldo stood up for one session and ends when it goes unused.
    Private,
}

/// One desktop the controller serves, as Query lists it.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
pub struct DesktopState {
    pub id: DesktopId,
    pub kind: DesktopKind,
    /// The connection a private desktop was stood up for; absent for the
    /// live desktop. A private desktop outlives its owner's connection, so
    /// the owner named here may no longer be connected.
    pub owner: Option<ConnectionId>,
    /// The driving session this desktop's one lease is held under, if any.
    pub driving_session: Option<DrivingSessionId>,
    /// The connection holding this desktop's lease, if any.
    pub driving_connection: Option<ConnectionId>,
}

/// The process environment that places a launched program on one private
/// desktop and nowhere else.
///
/// `unset` matters as much as `set`: it names every variable through which
/// the launching shell's environment would otherwise lead the program to
/// the live desktop.
#[derive(Clone, Debug, Default, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
pub struct LaunchEnvironment {
    /// Variables to set, by name.
    pub set: BTreeMap<String, String>,
    /// Variables to remove before the program starts.
    pub unset: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::DesktopSelector;

    #[test]
    fn selectors_use_the_tagged_shape_of_every_other_selector() {
        let cases = [
            (r#"{"type":"private"}"#, DesktopSelector::Private {}),
            (r#"{"type":"live"}"#, DesktopSelector::Live {}),
            (
                r#"{"type":"existing","desktop_id":"rampant-badger"}"#,
                DesktopSelector::Existing {
                    desktop_id: "rampant-badger".parse().unwrap(),
                },
            ),
        ];
        for (json, selector) in cases {
            assert_eq!(
                serde_json::from_str::<DesktopSelector>(json).unwrap(),
                selector
            );
            assert_eq!(serde_json::to_string(&selector).unwrap(), json);
        }
    }

    #[test]
    fn a_selector_naming_no_known_kind_of_desktop_is_refused() {
        for json in [
            r#"{"type":"own"}"#,
            r#"{"type":"existing"}"#,
            r#"{"type":"existing","desktop_id":"rampant-badger","output_id":"DP-1"}"#,
        ] {
            assert!(
                serde_json::from_str::<DesktopSelector>(json).is_err(),
                "accepted {json}"
            );
        }
    }
}
