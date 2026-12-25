//! Batches for the tests of code that runs under one.
//!
//! A backend works under a batch's [`ExecutionToken`] and has no part in how
//! the controller comes to grant it. Its tests take one from here, so that
//! what a batch needs to begin can change without them.

use std::time::Duration;

use waldo_protocol::DesktopId;

use crate::{Controller, ExecutionAuthority, ExecutionToken};

/// The token of a batch that nothing has cancelled.
pub fn token() -> ExecutionToken {
    let mut controller = controller();
    let live = controller.live_desktop();
    begin(&mut controller, live).cancellation().clone()
}

/// A controller for a test that follows one lease with another.
pub fn controller() -> Controller {
    Controller::new(Duration::from_secs(30))
}

/// Begins a batch on `desktop` for a new connection, which the authority's
/// session names as its owner.
pub fn begin(controller: &mut Controller, desktop: DesktopId) -> ExecutionAuthority {
    let owner = controller.connect();
    controller
        .begin_execution(desktop, owner, Duration::ZERO)
        .expect("a new connection can begin a batch on a desktop nobody drives")
}
