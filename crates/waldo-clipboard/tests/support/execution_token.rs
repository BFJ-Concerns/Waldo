use std::time::Duration;

use waldo_controller::{Controller, ExecutionToken};

pub fn token() -> ExecutionToken {
    let mut controller = Controller::new(Duration::from_secs(30));
    let connection = controller.connect();
    controller
        .begin_execution(controller.live_desktop(), connection, Duration::ZERO)
        .unwrap()
        .cancellation()
        .clone()
}
