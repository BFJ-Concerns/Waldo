//! The clipboard a circuit borrowed, given back by the process that outlives
//! the verifier, on a disposable Niri desktop.

use std::{
    io::{BufRead, BufReader, Write},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use waldo_action::ActionExecutor;
use waldo_clipboard::ClipboardExecutor;
use waldo_controller::{Controller, ExecutionToken};
use waldo_private_desktop::{DesktopSpec, PrivateDesktop};
use waldo_protocol::{Action, ActionOutput};
use waldo_verification::PrivateRoot;

const MIME: &str = "application/x-waldo-held-clipboard";

fn token() -> ExecutionToken {
    let mut controller = Controller::new(Duration::from_secs(60));
    let connection = controller.connect();
    controller
        .begin_execution(controller.live_desktop(), connection, Duration::ZERO)
        .unwrap()
        .cancellation()
        .clone()
}

/// Copies `payload` from this process, as an application would.
fn copy(desktop: &PrivateDesktop, payload: &[u8]) -> ClipboardExecutor {
    let owner = ClipboardExecutor::initialise(desktop.endpoints()).unwrap();
    owner
        .execute(
            &Action::ClipboardWrite {
                mime_type: MIME.into(),
                data_base64: BASE64.encode(payload),
            },
            &token(),
        )
        .unwrap();
    owner
}

fn clipboard(desktop: &PrivateDesktop) -> Vec<u8> {
    let read = ClipboardExecutor::initialise(desktop.endpoints())
        .unwrap()
        .execute(
            &Action::ClipboardRead {
                mime_type: MIME.into(),
            },
            &token(),
        )
        .unwrap();
    let Some(ActionOutput::Clipboard { data_base64, .. }) = read.output else {
        panic!("a read must return clipboard bytes");
    };
    BASE64.decode(data_base64).unwrap()
}

struct Holder {
    process: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}

impl Holder {
    fn start(desktop: &PrivateDesktop) -> Self {
        let environment = desktop.launch_environment();
        let mut command = Command::new(env!("CARGO_BIN_EXE_waldo-verification"));
        for name in &environment.unset {
            command.env_remove(name);
        }
        let mut process = command
            .arg("hold-clipboard")
            .envs(&environment.set)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut holder = Self {
            input: process.stdin.take().unwrap(),
            output: BufReader::new(process.stdout.take().unwrap()),
            process,
        };
        holder.expect_success(0);
        holder
    }

    fn expect_success(&mut self, request: u64) {
        let mut line = String::new();
        self.output.read_line(&mut line).unwrap();
        let reply: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(
            reply,
            serde_json::json!({ "request": request, "error": null })
        );
    }

    /// Closes the holder's input, as the verifier's exit does.
    fn leave(self) -> Child {
        self.process
    }
}

fn wait_for(what: &str, mut settled: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !settled() {
        assert!(Instant::now() < deadline, "{what}");
        thread::sleep(Duration::from_millis(50));
    }
}

#[test]
#[ignore = "requires Niri, Xvfb, AT-SPI and a systemd user manager"]
fn the_clipboard_is_given_back_and_served_after_the_verifier_goes() {
    let root = PrivateRoot::create_scratch("wclip").unwrap();
    let desktop =
        PrivateDesktop::start(&DesktopSpec::in_directory(root.path().join("desktop"))).unwrap();

    // The first verifier asks for the clipboard back; the second goes
    // without a word, as one that was killed does.
    for asks in [true, false] {
        let original = copy(&desktop, b"the operator's copy");
        let mut holder = Holder::start(&desktop);
        let circuit = copy(&desktop, b"the circuit's copy");
        assert_eq!(clipboard(&desktop), b"the circuit's copy");
        if asks {
            writeln!(holder.input, "restore").unwrap();
            holder.expect_success(1);
            writeln!(holder.input, "finish").unwrap();
        }
        let mut process = holder.leave();
        wait_for("the operator's clipboard was not given back", || {
            clipboard(&desktop) == b"the operator's copy"
        });
        // Neither of this process's own offers can be what answers.
        drop((original, circuit));
        assert_eq!(clipboard(&desktop), b"the operator's copy");
        assert!(process.try_wait().unwrap().is_none());

        let next = copy(&desktop, b"copied afterwards");
        wait_for("the holder outlived the clipboard it held", || {
            process.try_wait().unwrap().is_some()
        });
        assert!(process.wait().unwrap().success());
        assert_eq!(clipboard(&desktop), b"copied afterwards");
        drop(next);
    }
    assert_eq!(desktop.end(), None);
}
