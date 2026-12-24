//! Pinned live tests: inside a Niri session a virtual keyboard initialises
//! and reports an active layout its keymap lacks as a distinct mismatch.
//! That the keymap it types with is the compositor's own, and not the XKB
//! environment's, is held by `live_dispatch_types_with_the_compositors_keymap_and_honours_refusal`
//! inside the crate, which can read the keymap in use. The gate opts into
//! these tests when a live Niri session is available.

use std::sync::Arc;

use waldo_endpoints::DesktopEndpoints;
use waldo_protocol::{ErrorCode, ProtocolError};
use waldo_virtual_keyboard::{ActiveLayout, VirtualKeyboardExecutor};

#[test]
#[ignore = "requires a live Niri session"]
fn a_virtual_keyboard_initialises_in_the_live_session() {
    VirtualKeyboardExecutor::initialise(
        DesktopEndpoints::from_process_environment(),
        Arc::new(|| {
            Ok(ActiveLayout {
                index: 0,
                name: None,
            })
        }),
    )
    .expect("the live session offers a virtual keyboard with a keymap that compiles");
}

#[test]
#[ignore = "requires a live Niri session"]
fn an_active_layout_outside_the_keymap_is_a_distinct_mismatch_report() {
    let unavailable = match VirtualKeyboardExecutor::initialise(
        DesktopEndpoints::from_process_environment(),
        Arc::new(|| {
            Ok(ActiveLayout {
                index: 99,
                name: Some("Imaginary".into()),
            })
        }),
    ) {
        Ok(_) => panic!("a group the keymap lacks is reported, not clamped"),
        Err(unavailable) => unavailable,
    };
    // The keymap may not have caught up with the compositor yet, so a
    // later attempt can succeed.
    assert_eq!(unavailable.error.code, ErrorCode::BackendFailure);
    assert!(unavailable.error.retryable);
    assert!(
        unavailable.limitation.contains("Imaginary"),
        "{}",
        unavailable.limitation
    );
    let _: ProtocolError = unavailable.error;

    use std::sync::atomic::{AtomicU32, Ordering};
    use waldo_action::execute_batch;
    use waldo_protocol::{Action, ActionRoute, ReceiptStatus};

    let layout = Arc::new(AtomicU32::new(0));
    let executor = VirtualKeyboardExecutor::initialise(
        DesktopEndpoints::from_process_environment(),
        Arc::new({
            let layout = layout.clone();
            move || {
                Ok(ActiveLayout {
                    index: layout.load(Ordering::Relaxed),
                    name: None,
                })
            }
        }),
    )
    .unwrap();
    let mut controller = waldo_controller::Controller::new(std::time::Duration::from_secs(30));
    let connection = controller.connect();
    let authority = controller
        .begin_execution(
            controller.live_desktop(),
            connection,
            std::time::Duration::ZERO,
        )
        .unwrap();
    let attempt = || {
        execute_batch(
            &executor,
            &[Action::KeyChord {
                keys: vec!["shift".into()],
            }],
            authority.cancellation(),
        )
        .receipts
        .remove(0)
    };

    layout.store(99, Ordering::Relaxed);
    let failed = attempt();
    assert_eq!(failed.status, ReceiptStatus::Failed);
    let error = failed.error.unwrap();
    assert_eq!(error.code, ErrorCode::BackendFailure);
    assert!(error.retryable);

    layout.store(0, Ordering::Relaxed);
    let recovered = attempt();
    assert_eq!(recovered.status, ReceiptStatus::Executed);
    assert_eq!(recovered.route, Some(ActionRoute::VirtualKeyboard));

    let chord = Action::KeyChord {
        keys: vec!["shift".into()],
    };
    let changed = executor
        .execute_after_refresh(
            &chord,
            authority.cancellation(),
            || {
                layout.store(99, Ordering::Relaxed);
                Ok(())
            },
            || Ok(()),
            || panic!("a changed layout must stop before the final dispatch check"),
        )
        .unwrap_err();
    assert_eq!(changed.error().code, ErrorCode::BackendFailure);
    assert!(changed.error().retryable);
    assert!(
        changed
            .error()
            .message
            .contains("changed before key dispatch")
    );

    layout.store(0, Ordering::Relaxed);
    assert_eq!(attempt().status, ReceiptStatus::Executed);
    let stopped = executor
        .execute_after_refresh(
            &chord,
            authority.cancellation(),
            || {
                authority.cancellation().cancel();
                Ok(())
            },
            || panic!("a Stop during preparation must prevent the target check"),
            || panic!("a Stop during the target check must prevent dispatch"),
        )
        .unwrap_err();
    assert_eq!(stopped.error().code, ErrorCode::Cancelled);
}

#[test]
#[ignore = "requires a live Niri session"]
fn live_modifier_cleanup_reports_no_limitation_on_a_healthy_connection() {
    use waldo_action::ActionExecutor;
    use waldo_protocol::{Action, InputState};
    let executor = VirtualKeyboardExecutor::initialise(
        DesktopEndpoints::from_process_environment(),
        Arc::new(|| {
            Ok(ActiveLayout {
                index: 0,
                name: None,
            })
        }),
    )
    .unwrap();
    let mut controller = waldo_controller::Controller::new(std::time::Duration::from_secs(30));
    let connection = controller.connect();
    let authority = controller
        .begin_execution(
            controller.live_desktop(),
            connection,
            std::time::Duration::ZERO,
        )
        .unwrap();
    executor
        .execute(
            &Action::Key {
                key: "shift".into(),
                state: InputState::Pressed,
            },
            authority.cancellation(),
        )
        .unwrap();
    assert_eq!(executor.release_all(), None);
}
