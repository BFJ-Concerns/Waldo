use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{LogicalRect, OutputId, WindowId};

/// What to picture.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum SourceSelector {
    /// A whole screen.
    Output { output_id: OutputId },
    /// One window, where its `capture` in a query says that it can be. For any
    /// other, observe the output that shows it.
    Window { window_id: WindowId },
    /// Part of a screen.
    Region {
        output_id: OutputId,
        /// In whole logical pixels, within the output's `logical_bounds`.
        region: LogicalRect,
    },
}
