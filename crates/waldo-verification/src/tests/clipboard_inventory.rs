use std::{
    os::unix::fs::PermissionsExt,
    sync::{Mutex, MutexGuard},
};

use super::*;
use waldo_verification::PrivateRoot;

// Keep newly written executables out of concurrent process-spawn windows.
static FAKE_PASTE: Mutex<()> = Mutex::new(());

struct FakePaste {
    root: PrivateRoot,
    executable: PathBuf,
    _guard: MutexGuard<'static, ()>,
}

impl FakePaste {
    fn new() -> Self {
        let guard = FAKE_PASTE.lock().unwrap_or_else(|error| error.into_inner());
        let root = PrivateRoot::create_scratch("clipboard-inventory").unwrap();
        let executable = root.path().join("wl-paste");
        fs::write(
            &executable,
            r#"#!/bin/sh
set -eu
directory=${0%/*}
[ "$1" = --seat ]
scenario=$2
shift 2
printf '%s\n' "$*" >> "$directory/calls"
case "$1" in
    --list-types)
        case "$scenario" in
            list-failure)
                printf 'Verbindung fehlgeschlagen\n' >&2
                exit 1 ;;
            empty)
                printf 'Nothing is copied\n' >&2
                exit 1 ;;
            other-failure)
                printf 'Nothing is copied\n' >&2
                exit 8 ;;
        esac
        printf 'text/plain\napplication/octet-stream\napplication/x-empty\n'
        ;;
    --no-newline)
        [ "$2" = --type ]
        if [ "$scenario" = mime-failure ]; then
            printf 'Lecture impossible\n' >&2
            exit 1
        fi
        case "$3" in
            text/plain) printf hello ;;
            application/octet-stream) printf '\000\377\001' ;;
            application/x-empty) : ;;
            *) exit 8 ;;
        esac
        ;;
    *) exit 9 ;;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        Self {
            root,
            executable,
            _guard: guard,
        }
    }

    fn inventory(
        &self,
        scenario: &str,
    ) -> Result<Vec<RepresentationEvidence>, Box<dyn std::error::Error>> {
        clipboard_inventory_with(&self.executable, scenario)
    }

    fn calls(&self) -> Vec<String> {
        fs::read_to_string(self.root.path().join("calls"))
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }
}

#[test]
fn empty_selection_queries_offer_metadata_without_reading_a_payload() {
    let fake = FakePaste::new();
    assert!(fake.inventory("empty").unwrap().is_empty());
    assert_eq!(fake.calls(), ["--list-types"]);
}

#[test]
fn a_probe_that_cannot_launch_reports_the_executable() {
    let root = PrivateRoot::create_scratch("missing-wl-paste").unwrap();
    let path = root.path().join("missing-wl-paste");
    let error = clipboard_inventory_with(&path, "unknown").unwrap_err();
    assert!(
        error
            .to_string()
            .contains(&format!("could not run {} --list-types", path.display()))
    );
}

#[test]
fn populated_selection_preserves_mime_order_bytes_and_digests() {
    let expected = vec![
        RepresentationEvidence {
            mime_type: "text/plain".into(),
            bytes: 5,
            sha256: "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824".into(),
        },
        RepresentationEvidence {
            mime_type: "application/octet-stream".into(),
            bytes: 3,
            sha256: "47ffa3ea45a70b8a41c2c0825df323c00a8b7a01c1ea06083cc41dddcc001123".into(),
        },
        RepresentationEvidence {
            mime_type: "application/x-empty".into(),
            bytes: 0,
            sha256: "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".into(),
        },
    ];
    let fake = FakePaste::new();
    assert_eq!(fake.inventory("data").unwrap(), expected);
    assert_eq!(
        fake.calls(),
        [
            "--list-types",
            "--no-newline --type text/plain",
            "--no-newline --type application/octet-stream",
            "--no-newline --type application/x-empty",
        ],
    );
}

#[test]
fn failed_reads_are_errors_regardless_of_diagnostic_wording() {
    for (scenario, context) in [
        (
            "list-failure",
            "wl-paste --list-types failed (exit status: 1): Verbindung fehlgeschlagen",
        ),
        (
            "other-failure",
            "wl-paste --list-types failed (exit status: 8): Nothing is copied",
        ),
        (
            "mime-failure",
            "wl-paste failed for advertised MIME \"text/plain\"",
        ),
    ] {
        let fake = FakePaste::new();
        assert_eq!(fake.inventory(scenario).unwrap_err().to_string(), context);
    }
}

#[test]
fn failure_after_recovery_was_discharged_is_returned_unchanged() {
    let mut pending: Option<()> = None;
    let error = after_checks::<()>(Err("an invariant failed".into()), "restore", || {
        restore_pending(&mut pending, |_| {
            panic!("the clipboard was already restored")
        })
    })
    .unwrap_err();
    assert_eq!(error.to_string(), "an invariant failed");
}

#[test]
fn failed_recovery_leaves_the_snapshot_available_for_another_attempt() {
    let mut pending = Some("snapshot");
    let error = restore_pending(&mut pending, |_| Err("restore failed".into())).unwrap_err();
    assert_eq!(error.to_string(), "restore failed");
    assert_eq!(pending, Some("snapshot"));

    restore_pending(&mut pending, |snapshot| {
        assert_eq!(snapshot, "snapshot");
        Ok(())
    })
    .unwrap();
    assert!(pending.is_none());
}

#[test]
fn cleanup_runs_after_a_guarded_check_fails_and_preserves_both_errors() {
    let error = after_checks::<()>(
        Err("the provisional clipboard changed".into()),
        "clipboard session cleanup",
        || Err("Stop timed out".into()),
    )
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "the provisional clipboard changed; clipboard session cleanup also failed: Stop timed out"
    );
}
