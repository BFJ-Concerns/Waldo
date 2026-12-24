use std::os::unix::fs::symlink;

use super::*;
use crate::scripted_peer::{ScriptedPeer, Shortfall, stopped_reply};
use waldo_verification::PrivateRoot;

struct FakePaste {
    root: PrivateRoot,
    executable: PathBuf,
}

impl FakePaste {
    fn new() -> Self {
        let root = PrivateRoot::create_scratch("clipboard-inventory").unwrap();
        let executable = root.path().join("wl-paste");
        // The script is already executable. Each link gives it a private
        // directory for its call log without opening the script for writing.
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/wl-paste");
        symlink(script, &executable).unwrap();
        Self { root, executable }
    }

    fn inventory(
        &self,
        scenario: &str,
    ) -> Result<Vec<RepresentationEvidence>, Box<dyn std::error::Error>> {
        self.inventory_within(scenario, Duration::from_secs(20))
    }

    fn inventory_within(
        &self,
        scenario: &str,
        limit: Duration,
    ) -> Result<Vec<RepresentationEvidence>, Box<dyn std::error::Error>> {
        clipboard_inventory_with(&self.executable, scenario, Instant::now() + limit)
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
    let deadline = Instant::now() + Duration::from_secs(20);
    let error = clipboard_inventory_with(&path, "unknown", deadline).unwrap_err();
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
            "types-then-empty",
            "wl-paste --list-types failed (exit status: 1): Nothing is copied",
        ),
        (
            "silent",
            "wl-paste --list-types advertised no MIME types for the selection",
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
fn a_clipboard_that_never_answers_is_given_up_at_the_deadline() {
    for (scenario, named) in [
        ("stalled", "--list-types: no answer within"),
        ("mime-stalled", "MIME \"text/plain\": no answer within"),
    ] {
        let fake = FakePaste::new();
        let started = Instant::now();
        let error = fake
            .inventory_within(scenario, Duration::from_secs(1))
            .unwrap_err()
            .to_string();
        assert!(error.contains(named), "{error}");
        assert!(started.elapsed() < Duration::from_secs(20));
    }
}

/// The reply to an Act whose one action ended with `status`.
fn acted_reply(status: &str) -> Value {
    json!({"result": {"isError": false, "structuredContent": {"type": "acted", "result": {
        "receipts": [{"status": status}],
        "observation": {"id": 2}
    }}}})
}

#[test]
fn a_failed_guarded_check_still_stops_the_session_and_reports_both_errors() {
    let fake = FakePaste::new();
    let baseline = fake.inventory("data").unwrap();
    let mut unstopped = stopped_reply();
    unstopped["result"]["structuredContent"]["result"]["released_sessions"] = json!([]);
    for (stop, expected) in [
        (stopped_reply(), None),
        (unstopped, Some("clipboard session cleanup also failed")),
    ] {
        let directory = PrivateRoot::create_scratch("guarded-check").unwrap();
        let mut peer = ScriptedPeer::answering(
            directory.path(),
            &[acted_reply("executed"), acted_reply("failed"), stop],
        );
        let context = CleanupContext {
            directory: directory.path(),
            mcp_binary: Path::new("missing-mcp"),
            runtime: directory.path(),
            wl_paste: &fake.executable,
            output_id: "TEST-1",
            fixture_title: "unused",
            seat: "data",
            baseline: &baseline,
        };

        let error = context
            .guarded(
                &mut peer.mcp,
                1,
                "success",
                b"payload",
                CleanupExit::StopAfterSuccess,
            )
            .unwrap_err()
            .to_string();

        assert_eq!(peer.calls(), ["act", "act", "stop"]);
        assert!(
            error.contains("expected executed receipt, got failed"),
            "{error}"
        );
        match expected {
            Some(expected) => assert!(error.contains(expected), "{error}"),
            None => assert!(!error.contains("also failed"), "{error}"),
        }
    }
}

fn passing_summary() -> ClipboardSummary {
    ClipboardSummary {
        atomic_offer: AtomicOfferEvidence {
            advertised_mime_order: Vec::new(),
            requested_order_preserved: true,
            representations: Vec::new(),
            invalid_mime_refused_without_mutation: true,
        },
        direct_values: DirectValueEvidence {
            utf8_exact: true,
            nul_binary_exact: true,
            empty_exact: true,
            maximum_exact: true,
            over_maximum_refused_without_mutation: true,
        },
        preservation: PreservationEvidence {
            before: Vec::new(),
            after_explicit_restore: Vec::new(),
            external_source_copy_consumed: true,
            masked_destination_digest_matched: true,
            submission_accepted: true,
            paste_application_outcome: "inconclusive".into(),
            submit_application_outcome: "completed".into(),
            exact_after_explicit_restore: true,
        },
        unpreservable_prior_offer: UnpreservableOfferEvidence {
            receipt_status: "failed".into(),
            error_code: Some(UNPRESERVABLE_CODE.into()),
            key_chords_unchanged: true,
            clipboard_unchanged: true,
        },
        text_routes: vec![TextRouteEvidence {
            scenario: "accept".into(),
            receipt_status: "indeterminate".into(),
            route: Some("clipboard_paste".into()),
            application_outcome: "inconclusive".into(),
            destination_digest_matched: true,
            key_chords: 1,
            insert_attempts: 1,
            successful_application_outcome: false,
        }],
        cancellation: CancellationEvidence {
            receipt_status: "indeterminate".into(),
            error_code: Some("cancelled".into()),
            application_outcome: "inconclusive".into(),
            stop_released_session: true,
            destination_digest_matched: false,
            exact_after_cleanup: true,
        },
        cleanup: CleanupEvidence {
            exact_after_success: true,
            exact_after_failure: true,
            exact_after_disconnect: true,
        },
        keep: KeepEvidence {
            exact_before_cleanup: true,
            exact_after_cleanup: true,
            cleanup_error: None,
            original_inventory_restored: true,
            restoration_error: None,
            repeated_keep_failed_without_mutation: true,
            restore_after_keep_failed_without_mutation: true,
        },
        controller_socket_removed: true,
        problems: Vec::new(),
        teardown_error: None,
        privacy_scan: PrivacyScan {
            files_scanned: 0,
            leaks: Vec::new(),
        },
        generated_payload_leaks: 0,
        sensitive_payloads_retained: false,
    }
}

#[test]
fn each_failed_clipboard_check_is_named_alone() {
    assert_eq!(passing_summary().failures(), Vec::<String>::new());
    let failing: &[Shortfall<ClipboardSummary>] = &[
        (
            |summary| summary.atomic_offer.requested_order_preserved = false,
            "offered types kept their order",
        ),
        (
            |summary| summary.unpreservable_prior_offer.receipt_status = "executed".into(),
            "paste over an unpreservable clipboard refused",
        ),
        (
            |summary| summary.unpreservable_prior_offer.error_code = Some("internal".into()),
            "paste over an unpreservable clipboard refused",
        ),
        (
            |summary| summary.cancellation.error_code = Some("backend_failure".into()),
            "Stop came while the paste was waiting",
        ),
        (
            |summary| summary.text_routes[0].destination_digest_matched = false,
            "pasted text delivered to an accepting field",
        ),
        (
            |summary| summary.cleanup.exact_after_disconnect = false,
            "clipboard exact after a disconnection",
        ),
        (
            |summary| summary.preservation.submit_application_outcome = "failed".into(),
            "submission's application outcome",
        ),
        (
            |summary| {
                summary.keep.original_inventory_restored = false;
                summary.keep.restoration_error = Some("no answer".into());
            },
            "original clipboard given back (no answer)",
        ),
        (
            |summary| summary.controller_socket_removed = false,
            "controller socket removed",
        ),
        (
            |summary| summary.record_teardown_error(Some("still running".into())),
            "circuit ended cleanly (still running)",
        ),
    ];
    for &(fail, expected) in failing {
        let mut summary = passing_summary();
        fail(&mut summary);
        assert_eq!(summary.failures(), [expected]);
    }
}

#[test]
fn a_clipboard_not_given_back_at_the_end_hides_no_failed_check() {
    let root = PrivateRoot::create_scratch("not-given-back").unwrap();
    let mut summary = passing_summary();
    summary.direct_values.utf8_exact = false;
    let lost = || Err("no answer".into());

    let told = with_clipboard_given_back(root.path(), Ok(summary), lost()).unwrap();

    assert_eq!(
        told.failures(),
        [
            "UTF-8 text exact",
            "circuit ended cleanly (restoring the operator's clipboard: no answer)",
        ]
    );
    let saved: Value =
        serde_json::from_slice(&fs::read(root.path().join("summary.json")).unwrap()).unwrap();
    assert_eq!(
        saved["teardown_error"],
        "restoring the operator's clipboard: no answer"
    );
    let error = with_clipboard_given_back(root.path(), Err("no fixture".into()), lost())
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("no fixture") && error.contains("no answer"),
        "{error}"
    );
}

#[test]
fn a_refusal_counts_only_for_its_own_reason() {
    let refused = |code: &str| {
        json!({"result": {"structuredContent": {"result": {"receipts": [
            {"status": "failed", "error": {"code": code}}
        ]}}}})
    };
    assert!(first_refused_with(
        &refused("invalid_request"),
        "invalid_request"
    ));
    assert!(!first_refused_with(
        &refused("backend_failure"),
        "invalid_request"
    ));
}

#[test]
fn what_keep_showed_outlasts_a_failure_after_it() {
    let root = PrivateRoot::create_scratch("keep-result").unwrap();
    let mut summary = passing_summary();
    summary.keep.exact_after_cleanup = false;
    summary.keep.cleanup_error = Some("the kept clipboard was lost".into());
    summary.record_teardown_error(Some("the fixture is still running".into()));
    summary.record_teardown_error(Some("the socket remains".into()));

    let recorded = record(root.path(), summary, &[b"generated".to_vec()]).unwrap();

    assert_eq!(
        recorded.failures(),
        [
            "kept clipboard exact after Stop (the kept clipboard was lost)",
            "circuit ended cleanly (the fixture is still running; the socket remains)",
        ]
    );
    let saved: Value =
        serde_json::from_slice(&fs::read(root.path().join("summary.json")).unwrap()).unwrap();
    assert_eq!(
        saved["keep"]["cleanup_error"],
        "the kept clipboard was lost"
    );
    assert_eq!(
        saved["teardown_error"],
        "the fixture is still running; the socket remains"
    );
}
