//! Clipboard read proofs on a disposable Niri desktop.
#[path = "support/desktop_directory.rs"]
mod desktop_directory;
#[path = "support/execution_token.rs"]
mod execution_token;
#[path = "support/owner.rs"]
mod owner;

use std::{sync::mpsc, time::Duration};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use execution_token::token;
use waldo_action::ActionExecutor;
use waldo_clipboard::{ClipboardExecutor, regular_clipboard_is_empty, regular_clipboard_seat};
use waldo_private_desktop::{DesktopSpec, PrivateDesktop};
use waldo_protocol::{Action, ActionOutput};

#[test]
#[ignore = "requires Niri, Xvfb, AT-SPI and a systemd user manager"]
fn a_read_keeps_completed_bytes_when_the_offer_is_withdrawn() {
    let root = desktop_directory::DesktopDirectory::new();
    let desktop = PrivateDesktop::start(&DesktopSpec::in_directory(root.desktop_path())).unwrap();
    let executor = ClipboardExecutor::initialise(desktop.endpoints()).unwrap();
    let expected = b"one transfer";
    let withdrawing_owner = || {
        owner::Owner::start(
            desktop.endpoints().connect_wayland().unwrap(),
            Some(expected.to_vec()),
            true,
        )
    };

    {
        let owner = withdrawing_owner();
        let result = executor
            .execute(
                &Action::ClipboardRead {
                    mime_type: owner::MIME.into(),
                },
                &token(),
            )
            .unwrap();
        let Some(ActionOutput::Clipboard { data_base64, .. }) = result.output else {
            panic!("read must return clipboard bytes");
        };
        assert_eq!(BASE64.decode(data_base64).unwrap(), expected);
        owner
            .transfers
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("the owner served the read");
    }

    // Preservation must still refuse an offer that changes during a read.
    {
        let owner = withdrawing_owner();
        let error = executor.snapshot().unwrap_err();
        assert!(
            error.message.contains("clipboard ownership changed"),
            "{error:?}"
        );
        owner
            .transfers
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("the owner served the snapshot");
    }
    assert_eq!(desktop.end(), None);
}

#[test]
#[ignore = "requires Niri, Xvfb, AT-SPI and a systemd user manager"]
fn paste_leaves_a_new_clipboard_owner_in_place() {
    let root = desktop_directory::DesktopDirectory::new();
    let desktop = PrivateDesktop::start(&DesktopSpec::in_directory(root.desktop_path())).unwrap();
    let executor = ClipboardExecutor::initialise(desktop.endpoints()).unwrap();
    let start_owner = |payload: &[u8]| {
        owner::Owner::start(
            desktop.endpoints().connect_wayland().unwrap(),
            Some(payload.to_vec()),
            false,
        )
    };
    let cancellation = token();
    let mut empty = executor.snapshot_for_paste(&cancellation).unwrap();
    executor
        .offer_paste_text("temporary", &mut empty, &cancellation)
        .unwrap();
    executor.restore_paste(empty, &cancellation).unwrap();
    assert!(
        waldo_clipboard::regular_clipboard_is_empty(
            desktop.endpoints(),
            &waldo_clipboard::regular_clipboard_seat(desktop.endpoints()).unwrap(),
        )
        .unwrap()
    );

    let mut empty = executor.snapshot_for_paste(&cancellation).unwrap();
    executor
        .offer_paste_text("temporary", &mut empty, &cancellation)
        .unwrap();
    {
        let replacement = start_owner(b"replacement for empty clipboard");
        executor.restore_paste(empty, &cancellation).unwrap();
        let read = executor
            .execute(
                &Action::ClipboardRead {
                    mime_type: owner::MIME.into(),
                },
                &cancellation,
            )
            .unwrap();
        let Some(ActionOutput::Clipboard { data_base64, .. }) = read.output else {
            panic!("the new owner must survive restoration to an empty clipboard");
        };
        assert_eq!(
            BASE64.decode(data_base64).unwrap(),
            b"replacement for empty clipboard"
        );
        drop(replacement);
    }

    let previous = start_owner(b"previous");
    let mut oversized_snapshot = executor.snapshot_for_paste(&cancellation).unwrap();
    let failure = executor
        .offer_paste_text(
            &"x".repeat(16 * 1024 * 1024),
            &mut oversized_snapshot,
            &cancellation,
        )
        .unwrap_err();
    assert!(matches!(
        failure,
        waldo_action::ActionExecutionFailure::NotExecuted { .. }
    ));
    assert_eq!(
        failure.error().code,
        waldo_protocol::ErrorCode::UnsupportedCapability
    );
    previous
        .transfers
        .recv_timeout(std::time::Duration::from_secs(30))
        .unwrap();
    let mut snapshot = executor.snapshot_for_paste(&cancellation).unwrap();
    previous
        .transfers
        .recv_timeout(std::time::Duration::from_secs(30))
        .expect("the old owner served the snapshot");
    let replacement = start_owner(b"replacement");

    let failure = executor
        .offer_paste_text("temporary", &mut snapshot, &cancellation)
        .unwrap_err();
    assert!(matches!(
        failure,
        waldo_action::ActionExecutionFailure::NotExecuted { .. }
    ));
    assert_eq!(
        failure.error().code,
        waldo_protocol::ErrorCode::BackendFailure
    );
    assert!(failure.error().retryable);
    assert!(
        failure
            .error()
            .message
            .contains("clipboard ownership changed")
    );
    let read = executor
        .execute(
            &Action::ClipboardRead {
                mime_type: owner::MIME.into(),
            },
            &cancellation,
        )
        .unwrap();
    let Some(ActionOutput::Clipboard { data_base64, .. }) = read.output else {
        panic!("read must return clipboard bytes");
    };
    assert_eq!(BASE64.decode(data_base64).unwrap(), b"replacement");
    replacement
        .transfers
        .recv_timeout(std::time::Duration::from_secs(30))
        .expect("the new owner still served the read");
    let mut snapshot = executor.snapshot_for_paste(&cancellation).unwrap();
    executor
        .offer_paste_text("temporary", &mut snapshot, &cancellation)
        .unwrap();
    executor
        .confirm_paste_offer(&snapshot, &cancellation)
        .unwrap();
    let late_owner = start_owner(b"late replacement");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        if let Err(error) = executor.check_paste_offer(&snapshot) {
            assert!(error.message.contains("clipboard ownership changed"));
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the worker did not observe ownership loss"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    executor.restore_paste(snapshot, &cancellation).unwrap();

    let read = executor
        .execute(
            &Action::ClipboardRead {
                mime_type: owner::MIME.into(),
            },
            &cancellation,
        )
        .unwrap();
    let Some(ActionOutput::Clipboard { data_base64, .. }) = read.output else {
        panic!("read must return clipboard bytes");
    };
    assert_eq!(BASE64.decode(data_base64).unwrap(), b"late replacement");
    drop((late_owner, replacement, previous));
    assert_eq!(desktop.end(), None);
}

#[test]
#[ignore = "requires Niri, Xvfb, AT-SPI and a systemd user manager"]
fn checking_selection_does_not_request_a_transfer() {
    let root = desktop_directory::DesktopDirectory::new();
    let desktop = PrivateDesktop::start(&DesktopSpec::in_directory(root.desktop_path())).unwrap();
    let endpoints = desktop.endpoints();
    let seat = regular_clipboard_seat(endpoints).unwrap();
    assert!(regular_clipboard_is_empty(endpoints, &seat).unwrap());

    let executor = ClipboardExecutor::initialise(endpoints).unwrap();
    let owner = owner::Owner::start(
        endpoints.connect_wayland().unwrap(),
        Some(b"probe did not consume this".to_vec()),
        true,
    );
    assert!(!regular_clipboard_is_empty(endpoints, &seat).unwrap());
    assert_eq!(owner.transfers.try_recv(), Err(mpsc::TryRecvError::Empty));
    assert!(
        executor
            .execute(
                &Action::ClipboardRead {
                    mime_type: owner::MIME.into(),
                },
                &token(),
            )
            .is_ok()
    );
    owner
        .transfers
        .recv_timeout(Duration::from_secs(30))
        .expect("the explicit read requested a transfer");
    assert!(
        owner
            .transfers
            .recv_timeout(Duration::from_millis(200))
            .is_err(),
        "one read asked for a second transfer"
    );
    drop(owner);
    assert_eq!(desktop.end(), None);
}
