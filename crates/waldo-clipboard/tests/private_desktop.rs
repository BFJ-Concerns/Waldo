//! Clipboard read proofs on a disposable Niri desktop.
#[path = "support/desktop_directory.rs"]
mod desktop_directory;
#[path = "support/execution_token.rs"]
mod execution_token;
#[path = "support/owner.rs"]
mod owner;

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use execution_token::token;
use waldo_action::ActionExecutor;
use waldo_clipboard::ClipboardExecutor;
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
            .try_recv()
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
            .try_recv()
            .expect("the owner served the snapshot");
    }
    assert_eq!(desktop.end(), None);
}
