use std::{
    fs,
    io::Write,
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use waldo_endpoints::DesktopEndpoints;
use waldo_verification::PrivacyScan;

use crate::{
    clipboard_holder::ClipboardHolder,
    outside_in::{
        McpClient, Options, RuntimeHarness, accessibility_action, accessibility_handle_with_role,
        act_failure, after_checks, check_stop_response, every_step, failure, focused_output,
        legacy_fixture_command, observe_accessibility, observe_accessibility_transient,
        observe_without_accessibility, reached, require_stop, scanned, stop_after_failure,
        with_unpassed, write_json,
    },
    owned_process::{ChildGuard, output_within},
};

/// How long the clipboard may take to be read or to become what is expected.
const CLIPBOARD_LIMIT: Duration = Duration::from_secs(8);

const MAX_CLIPBOARD_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Serialize)]
pub struct ClipboardSummary {
    atomic_offer: AtomicOfferEvidence,
    direct_values: DirectValueEvidence,
    preservation: PreservationEvidence,
    unpreservable_prior_offer: UnpreservableOfferEvidence,
    text_routes: Vec<TextRouteEvidence>,
    cancellation: CancellationEvidence,
    cleanup: CleanupEvidence,
    keep: KeepEvidence,
    /// What went wrong in a check that no field above explains.
    problems: Vec<String>,
    controller_socket_removed: bool,
    /// What the circuit could not end or remove afterwards.
    teardown_error: Option<String>,
    privacy_scan: PrivacyScan,
    generated_payload_leaks: usize,
    sensitive_payloads_retained: bool,
}

/// How a paste is refused where the clipboard it would replace is too large to
/// keep.
const UNPRESERVABLE_CODE: &str = "unsupported_capability";

/// The checks a run can fail before it has a summary, by the names both the
/// summary and an error that ends the run early give them.
mod named {
    pub const PASTE_REACHED: &str = "paste reached the masked field";
    pub const SUBMISSION: &str = "submission accepted";
    pub const PASTE_OUTCOME: &str = "paste's application outcome";
    pub const SUBMISSION_OUTCOME: &str = "submission's application outcome";
    pub const UNPRESERVABLE_REFUSED: &str = "paste over an unpreservable clipboard refused";
    pub const UNPRESERVABLE_NO_KEYS: &str = "no keys sent over an unpreservable clipboard";
    pub const UNPRESERVABLE_KEPT: &str = "unpreservable clipboard left alone";
    pub const TEXT_DELIVERED: &str = "pasted text delivered to an accepting field";
    pub const STOP_IN_TIME: &str = "Stop came while the paste was waiting";
    pub const CANCELLED_EXACT: &str = "clipboard exact after a cancelled paste";
    pub const KEPT_EXACT: &str = "kept clipboard exact before Stop";
    pub const KEEP_ONCE: &str = "repeated Keep refused without changing the clipboard";
    pub const NO_RESTORE_AFTER_KEEP: &str =
        "Restore after Keep refused without changing the clipboard";
    pub const KIND_ORDER: &str = "offered types kept their order";
    pub const INVALID_REFUSED: &str = "invalid type refused without changing the clipboard";
    pub const UTF8: &str = "UTF-8 text exact";
    pub const BINARY: &str = "binary data with NUL exact";
    pub const EMPTY: &str = "empty value exact";
    pub const LARGEST: &str = "largest value exact";
    pub const OVER_REFUSED: &str = "value over the limit refused without changing the clipboard";
    pub const RESTORED: &str = "clipboard exact after Restore";
}

/// Whether a paste was refused for the clipboard it would have replaced.
fn refused_as_unpreservable(receipt_status: &str, error_code: Option<&str>) -> bool {
    receipt_status == "failed" && error_code == Some(UNPRESERVABLE_CODE)
}

impl ClipboardSummary {
    /// Every check this run did not pass; an empty list is its acceptance.
    pub fn failures(&self) -> Vec<String> {
        let preservation = &self.preservation;
        let mut failures = [
            (
                self.atomic_offer.requested_order_preserved,
                named::KIND_ORDER,
            ),
            (
                self.atomic_offer.invalid_mime_refused_without_mutation,
                named::INVALID_REFUSED,
            ),
            (self.direct_values.utf8_exact, named::UTF8),
            (self.direct_values.nul_binary_exact, named::BINARY),
            (self.direct_values.empty_exact, named::EMPTY),
            (self.direct_values.maximum_exact, named::LARGEST),
            (
                self.direct_values.over_maximum_refused_without_mutation,
                named::OVER_REFUSED,
            ),
            (preservation.exact_after_explicit_restore, named::RESTORED),
            (
                preservation.external_source_copy_consumed,
                "copy made in the application",
            ),
            (
                preservation.masked_destination_digest_matched,
                named::PASTE_REACHED,
            ),
            (preservation.submission_accepted, named::SUBMISSION),
            (
                accepted_application_outcome(&preservation.paste_application_outcome),
                named::PASTE_OUTCOME,
            ),
            (
                accepted_application_outcome(&preservation.submit_application_outcome),
                named::SUBMISSION_OUTCOME,
            ),
            (
                refused_as_unpreservable(
                    &self.unpreservable_prior_offer.receipt_status,
                    self.unpreservable_prior_offer.error_code.as_deref(),
                ),
                named::UNPRESERVABLE_REFUSED,
            ),
            (
                self.unpreservable_prior_offer.key_chords_unchanged,
                named::UNPRESERVABLE_NO_KEYS,
            ),
            (
                self.unpreservable_prior_offer.clipboard_unchanged,
                named::UNPRESERVABLE_KEPT,
            ),
            (
                self.text_routes
                    .iter()
                    .any(|case| case.scenario == "accept" && case.delivered()),
                named::TEXT_DELIVERED,
            ),
            (
                self.cancellation.error_code.as_deref() == Some("cancelled"),
                named::STOP_IN_TIME,
            ),
            (
                self.cancellation.stop_released_session,
                "Stop released the cancelled session",
            ),
            (
                self.cancellation.exact_after_cleanup,
                named::CANCELLED_EXACT,
            ),
            (
                self.cleanup.exact_after_success,
                "clipboard exact after Stop following success",
            ),
            (
                self.cleanup.exact_after_failure,
                "clipboard exact after Stop following failure",
            ),
            (
                self.cleanup.exact_after_disconnect,
                "clipboard exact after a disconnection",
            ),
            (self.keep.exact_before_cleanup, named::KEPT_EXACT),
            (
                self.keep.repeated_keep_failed_without_mutation,
                named::KEEP_ONCE,
            ),
            (
                self.keep.restore_after_keep_failed_without_mutation,
                named::NO_RESTORE_AFTER_KEEP,
            ),
            (self.controller_socket_removed, "controller socket removed"),
            (
                !self.sensitive_payloads_retained,
                "no sensitive payloads retained",
            ),
        ]
        .into_iter()
        .filter(|(passed, _)| !passed)
        .map(|(_, check)| check.to_owned())
        .collect::<Vec<_>>();
        failures.extend(self.problems.iter().cloned());
        for (passed, check, error) in [
            (
                self.keep.exact_after_cleanup,
                "kept clipboard exact after Stop",
                &self.keep.cleanup_error,
            ),
            (
                self.keep.original_inventory_restored,
                "original clipboard given back",
                &self.keep.restoration_error,
            ),
            (
                self.teardown_error.is_none(),
                "circuit ended cleanly",
                &self.teardown_error,
            ),
        ] {
            if !passed {
                failures.push(match error {
                    Some(error) => format!("{check} ({error})"),
                    None => check.to_owned(),
                });
            }
        }
        failures
    }
}

#[derive(Debug, Serialize)]
struct AtomicOfferEvidence {
    advertised_mime_order: Vec<String>,
    requested_order_preserved: bool,
    representations: Vec<RepresentationEvidence>,
    invalid_mime_refused_without_mutation: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
struct RepresentationEvidence {
    mime_type: String,
    bytes: usize,
    sha256: String,
}

#[derive(Debug, Serialize)]
struct DirectValueEvidence {
    utf8_exact: bool,
    nul_binary_exact: bool,
    empty_exact: bool,
    maximum_exact: bool,
    over_maximum_refused_without_mutation: bool,
}

#[derive(Debug, Serialize)]
struct PreservationEvidence {
    before: Vec<RepresentationEvidence>,
    after_explicit_restore: Vec<RepresentationEvidence>,
    external_source_copy_consumed: bool,
    masked_destination_digest_matched: bool,
    submission_accepted: bool,
    paste_application_outcome: String,
    submit_application_outcome: String,
    exact_after_explicit_restore: bool,
}

#[derive(Debug, Serialize)]
struct TextRouteEvidence {
    scenario: String,
    receipt_status: String,
    route: Option<String>,
    application_outcome: String,
    destination_digest_matched: bool,
    key_chords: u64,
    insert_attempts: u64,
    successful_application_outcome: bool,
}

impl TextRouteEvidence {
    fn delivered(&self) -> bool {
        masked_paste_delivered(
            &self.receipt_status,
            self.route.as_deref(),
            &self.application_outcome,
            self.destination_digest_matched,
        )
    }
}

#[derive(Debug, Serialize)]
struct CancellationEvidence {
    receipt_status: String,
    /// `cancelled` where the Stop ended the paste, and another code where the
    /// paste had run out its own time before the Stop came.
    error_code: Option<String>,
    application_outcome: String,
    stop_released_session: bool,
    destination_digest_matched: bool,
    exact_after_cleanup: bool,
}

#[derive(Debug, Serialize)]
struct UnpreservableOfferEvidence {
    receipt_status: String,
    error_code: Option<String>,
    key_chords_unchanged: bool,
    clipboard_unchanged: bool,
}

#[derive(Debug, Serialize)]
struct CleanupEvidence {
    exact_after_success: bool,
    exact_after_failure: bool,
    exact_after_disconnect: bool,
}

#[derive(Debug, Serialize)]
struct KeepEvidence {
    exact_before_cleanup: bool,
    exact_after_cleanup: bool,
    cleanup_error: Option<String>,
    original_inventory_restored: bool,
    restoration_error: Option<String>,
    repeated_keep_failed_without_mutation: bool,
    restore_after_keep_failed_without_mutation: bool,
}

#[derive(Clone, Debug, Deserialize)]
struct FixtureState {
    source_title: String,
    destination_title: String,
    source_digest: String,
    scenario: String,
    control_sequence: u64,
    copy_count: u64,
    key_chords: u64,
    insert_attempts: u64,
    destination_mask: String,
    destination_digest: String,
    digest_matches: bool,
    submission_count: u64,
    accepted: bool,
}

struct TransientDirectory(PathBuf);

impl TransientDirectory {
    fn create(seed: u64) -> Result<Self, Box<dyn std::error::Error>> {
        Self::create_with_shared_memory(seed, Path::new("/dev/shm"))
    }

    fn create_with_shared_memory(
        seed: u64,
        shared_memory: &Path,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let base = if shared_memory.is_dir() {
            shared_memory.to_path_buf()
        } else {
            std::env::temp_dir()
        };
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let path = base.join(format!(
            "waldo-clipboard-{}-{seed:x}-{nonce}",
            std::process::id()
        ));
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Self(path))
    }

    fn remove(&mut self) -> Result<(), std::io::Error> {
        if self.0.exists() {
            fs::remove_dir_all(&self.0)?;
        }
        Ok(())
    }
}

impl Drop for TransientDirectory {
    fn drop(&mut self) {
        let _ = self.remove();
    }
}

pub fn run(options: Options) -> Result<ClipboardSummary, Box<dyn std::error::Error>> {
    let mut holder = ClipboardHolder::start()?;
    let directory = options.evidence_directory.clone();
    let result = run_with_clipboard(options, &mut holder);
    with_clipboard_given_back(&directory, result, holder.give_back())
}

/// The circuit's result once the clipboard has been asked back for the last
/// time. A failure of that joins the finished summary and hides no check in it.
fn with_clipboard_given_back(
    directory: &Path,
    result: Result<ClipboardSummary, Box<dyn std::error::Error>>,
    given_back: Result<(), Box<dyn std::error::Error>>,
) -> Result<ClipboardSummary, Box<dyn std::error::Error>> {
    const OPERATION: &str = "restoring the operator's clipboard";
    let summary = match (result, given_back) {
        (Ok(mut summary), Err(error)) => {
            summary.record_teardown_error(Some(format!("{OPERATION}: {error}")));
            summary
        }
        (result, given_back) => return after_checks(result, OPERATION, || given_back),
    };
    write_json(directory.join("summary.json"), &summary)?;
    Ok(summary)
}

fn run_with_clipboard(
    options: Options,
    holder: &mut ClipboardHolder,
) -> Result<ClipboardSummary, Box<dyn std::error::Error>> {
    let mut harness = RuntimeHarness::start(&options)?;
    let checks = run_checks(&options, &mut harness, holder);
    match stop_after_failure(checks, &mut harness.mcp) {
        Ok((summary, payloads)) => conclude(&options, harness, summary, &payloads),
        Err(error) => after_checks(Err(error), "ending the circuit", || {
            harness.shutdown().map(drop)
        }),
    }
}

/// Ends the controller, scans the evidence and writes the summary, which
/// keeps every result reached before a failure in any of that.
fn conclude(
    options: &Options,
    harness: RuntimeHarness,
    mut summary: ClipboardSummary,
    payloads: &[Vec<u8>],
) -> Result<ClipboardSummary, Box<dyn std::error::Error>> {
    let shutdown = harness.shutdown();
    summary.controller_socket_removed = shutdown.as_ref().is_ok_and(|(_, removed)| *removed);
    summary.record_teardown_error(failure(&shutdown));
    record(&options.evidence_directory, summary, payloads)
}

impl ClipboardSummary {
    fn record_teardown_error(&mut self, error: Option<String>) {
        self.teardown_error = match (self.teardown_error.take(), error) {
            (Some(earlier), Some(error)) => Some(format!("{earlier}; {error}")),
            (earlier, error) => earlier.or(error),
        };
    }
}

fn record(
    directory: &Path,
    mut summary: ClipboardSummary,
    payloads: &[Vec<u8>],
) -> Result<ClipboardSummary, Box<dyn std::error::Error>> {
    let payloads: Vec<_> = payloads
        .iter()
        .map(|payload| ("generated-clipboard-payload", payload.as_slice()))
        .collect();
    let (scan, scan_error) = scanned(directory, &payloads);
    summary.record_teardown_error(scan_error);
    summary.privacy_scan = scan;
    summary.generated_payload_leaks = summary.privacy_scan.leaks.len();
    summary.sensitive_payloads_retained = summary.generated_payload_leaks != 0;
    write_json(directory.join("summary.json"), &summary)?;
    write_json(directory.join("privacy-scan.json"), &summary.privacy_scan)?;
    Ok(summary)
}

/// What the checks found, and the payloads evidence must not hold.
type Findings = (ClipboardSummary, Vec<Vec<u8>>);

/// Runs every check and gives the clipboard back. Returns what was found,
/// for [`conclude`] to complete, and the payloads evidence must not hold. A
/// check that keeps the rest from running is an error, which also names those
/// that had already failed.
fn run_checks(
    options: &Options,
    harness: &mut RuntimeHarness,
    holder: &mut ClipboardHolder,
) -> Result<Findings, Box<dyn std::error::Error>> {
    let mut unpassed = Vec::new();
    find(options, harness, holder, &mut unpassed).map_err(|error| with_unpassed(error, &unpassed))
}

fn find(
    options: &Options,
    harness: &mut RuntimeHarness,
    holder: &mut ClipboardHolder,
    unpassed: &mut Vec<String>,
) -> Result<Findings, Box<dyn std::error::Error>> {
    let mut problems = Vec::new();
    let mut check = |passed: bool, what: &str| {
        if !passed {
            unpassed.push(what.to_owned());
        }
    };
    let mut transient = TransientDirectory::create(options.seed)?;
    let state_path = transient.0.join("fixture-state.json");
    let control_path = transient.0.join("fixture-control.json");
    let secret_path = transient.0.join("source-secret");
    write_json(
        control_path.clone(),
        &json!({"sequence": 0, "scenario": "accept", "expected_digest": "fixture-owned"}),
    )?;
    let mut fixture = ChildGuard::spawn_group(
        legacy_fixture_command(options, &options.evidence_directory)?
            .args(["--state", path_text(&state_path)?])
            .args(["--control", path_text(&control_path)?])
            .args(["--secret-handoff", path_text(&secret_path)?]),
    )?;
    let initial_fixture = wait_for_fixture(&state_path, |_| true)?;
    let source_secret = read_and_remove_secret(&secret_path)?;
    if crate::digest::sha256_bytes(&source_secret)? != initial_fixture.source_digest {
        return Err("fixture secret handoff did not match its published digest".into());
    }
    let output_id = focused_output()?;
    let seat =
        waldo_clipboard::regular_clipboard_seat(&DesktopEndpoints::from_process_environment())
            .map_err(|error| format!("discover regular clipboard seat: {}", error.message))?;
    let before = clipboard_inventory(&seat)?;
    let initial_observation = observe_without_accessibility(
        &mut harness.mcp,
        &output_id,
        &initial_fixture.destination_title,
        &options.evidence_directory,
        "clipboard-initial",
    )?;
    let mut clipboard_observation_id = initial_observation.id;
    let preserved = act_chained(
        &mut harness.mcp,
        &mut clipboard_observation_id,
        vec![json!({"type": "clipboard_preserve"})],
        Vec::new(),
    )?;
    require_receipt(&preserved, "executed")?;
    write_stage(&options.evidence_directory, "clipboard_preserved")?;
    let preservation_id = first_output(&preserved)["preservation_id"]
        .as_u64()
        .ok_or("ClipboardPreserve returned no preservation id")?;

    let html = format!("<b>Waldo {:x}</b>", options.seed);
    let plain = format!("Waldo plain {:x}", options.seed);
    let mut generated_payloads = vec![
        source_secret,
        html.as_bytes().to_vec(),
        plain.as_bytes().to_vec(),
    ];
    let atomic_action = clipboard_offer(&[
        ("text/html", html.as_bytes()),
        ("text/plain", plain.as_bytes()),
    ]);
    let atomic = act_chained_retry_focus_once(
        &mut harness.mcp,
        &mut clipboard_observation_id,
        vec![atomic_action.clone()],
        Vec::new(),
        &output_id,
        &initial_fixture.destination_title,
        &options.evidence_directory,
    )?;
    require_receipt(&atomic, "executed")?;
    let atomic_inventory = clipboard_inventory(&seat)?;
    let advertised_atomic_order = atomic_inventory
        .iter()
        .map(|representation| representation.mime_type.clone())
        .collect::<Vec<_>>();
    let requested_atomic_order = ["text/html", "text/plain"];
    let requested_order_preserved = advertised_atomic_order
        .iter()
        .map(String::as_str)
        .eq(requested_atomic_order);
    check(requested_order_preserved, named::KIND_ORDER);
    let atomic_round_trip = read_representations(
        &mut harness.mcp,
        &mut clipboard_observation_id,
        &["text/html", "text/plain"],
    )?;
    let expected_atomic = evidence_for(&[
        ("text/html", html.as_bytes()),
        ("text/plain", plain.as_bytes()),
    ])?;
    if atomic_round_trip != expected_atomic {
        return Err("atomic MIME representations did not round-trip exactly".into());
    }
    write_stage(&options.evidence_directory, "atomic_offer_verified")?;

    let invalid = act_chained(
        &mut harness.mcp,
        &mut clipboard_observation_id,
        vec![clipboard_offer(&[("", b"invalid")])],
        Vec::new(),
    )?;
    let invalid_refused =
        is_invalid_request(&invalid) && clipboard_inventory(&seat)? == atomic_inventory;
    check(invalid_refused, named::INVALID_REFUSED);
    if invalid_refused {
        write_stage(&options.evidence_directory, "invalid_offer_refused")?;
    }

    let utf8 = format!("Grüße £ {:x}", options.seed);
    let binary = b"A\0B\0C".to_vec();
    let empty = Vec::new();
    generated_payloads.extend([utf8.as_bytes().to_vec(), binary.clone(), empty.clone()]);
    let utf8_exact = write_and_read(
        &mut harness.mcp,
        &mut clipboard_observation_id,
        "text/plain;charset=utf-8",
        utf8.as_bytes(),
    )?;
    check(utf8_exact, named::UTF8);
    let nul_binary_exact = write_and_read(
        &mut harness.mcp,
        &mut clipboard_observation_id,
        "application/octet-stream",
        &binary,
    )?;
    check(nul_binary_exact, named::BINARY);
    let empty_exact = write_and_read(
        &mut harness.mcp,
        &mut clipboard_observation_id,
        "application/x-waldo-empty",
        &empty,
    )?;
    check(empty_exact, named::EMPTY);
    write_stage(&options.evidence_directory, "direct_values_verified")?;

    let maximum = vec![b'Z'; MAX_CLIPBOARD_BYTES];
    let maximum_digest = crate::digest::sha256_bytes(&maximum)?;
    let maximum_exact = write_and_read_digest(
        &mut harness.mcp,
        &mut clipboard_observation_id,
        "application/x-waldo-boundary",
        &maximum,
    )? == maximum_digest;
    check(maximum_exact, named::LARGEST);
    let before_over = clipboard_inventory(&seat)?;
    let over_maximum = vec![b'Y'; MAX_CLIPBOARD_BYTES + 1];
    let over = act_chained(
        &mut harness.mcp,
        &mut clipboard_observation_id,
        vec![clipboard_write(
            "application/x-waldo-boundary",
            &over_maximum,
        )],
        Vec::new(),
    )?;
    let over_refused = is_invalid_request(&over) && clipboard_inventory(&seat)? == before_over;
    check(over_refused, named::OVER_REFUSED);
    if maximum_exact && over_refused {
        write_stage(&options.evidence_directory, "size_boundary_verified")?;
    }

    let atomic_again = act_chained(
        &mut harness.mcp,
        &mut clipboard_observation_id,
        vec![atomic_action],
        Vec::new(),
    )?;
    require_receipt(&atomic_again, "executed")?;
    write_stage(&options.evidence_directory, "external_copy_ready")?;

    let source_observation = observe_accessibility(
        &mut harness.mcp,
        &output_id,
        &initial_fixture.source_title,
        &options.evidence_directory,
        "clipboard-source",
    )?;
    let (copy_handle, copy_action) =
        accessibility_action(&source_observation, "Copy generated value")?;
    let copied = act(
        &mut harness.mcp,
        source_observation.id,
        vec![json!({
            "type": "accessibility",
            "element": copy_handle,
            "operation": {"type": "invoke", "action": copy_action}
        })],
        Vec::new(),
    )?;
    require_receipt(&copied, "executed")?;
    let copied_state = reached("the copy", &copied, || {
        wait_for_fixture(&state_path, |state| state.copy_count >= 1)
    })?;

    let destination_observation = observe_accessibility(
        &mut harness.mcp,
        &output_id,
        &initial_fixture.destination_title,
        &options.evidence_directory,
        "clipboard-destination",
    )?;
    let digest_handle = accessibility_handle_with_role(
        &destination_observation,
        "Destination digest matched",
        "checkbox",
    )?;
    let pasted = act(
        &mut harness.mcp,
        destination_observation.id,
        vec![json!({"type": "key_chord", "keys": ["Control", "v"]})],
        vec![json!({
            "type": "element_state",
            "element": digest_handle,
            "state": "checked",
            "present": true
        })],
    )?;
    let pasted_state = reached("the paste into the masked field", &pasted, || {
        wait_for_fixture(&state_path, |state| state.digest_matches)
    })?;
    let paste_reached_masked_field = pasted_state.digest_matches
        && !pasted_state.destination_mask.is_empty()
        && pasted_state.destination_digest == initial_fixture.source_digest;
    check(paste_reached_masked_field, named::PASTE_REACHED);
    check(
        accepted_application_outcome(&application_outcome(&pasted)),
        named::PASTE_OUTCOME,
    );
    let submit_observation = observe_accessibility_transient(
        &mut harness.mcp,
        &output_id,
        &initial_fixture.destination_title,
        &transient.0,
    )?;
    let (submit_handle, submit_action) =
        accessibility_action(&submit_observation, "Submit masked destination")?;
    let accepted_handle =
        accessibility_handle_with_role(&submit_observation, "Submission accepted", "checkbox")?;
    let submitted = act(
        &mut harness.mcp,
        submit_observation.id,
        vec![json!({
            "type": "accessibility",
            "element": submit_handle,
            "operation": {"type": "invoke", "action": submit_action}
        })],
        vec![json!({
            "type": "element_state",
            "element": accepted_handle,
            "state": "checked",
            "present": true
        })],
    )?;
    let submitted_state = reached("the submission", &submitted, || {
        wait_for_fixture(&state_path, |state| state.accepted)
    })?;
    let submission_accepted = submitted_state.accepted && submitted_state.submission_count >= 1;
    check(submission_accepted, named::SUBMISSION);
    check(
        accepted_application_outcome(&application_outcome(&submitted)),
        named::SUBMISSION_OUTCOME,
    );

    let restore_observation = observe_without_accessibility(
        &mut harness.mcp,
        &output_id,
        &initial_fixture.destination_title,
        &options.evidence_directory,
        "clipboard-before-restore",
    )?;
    let restored = act(
        &mut harness.mcp,
        restore_observation.id,
        vec![json!({
            "type": "clipboard_restore",
            "preservation_id": preservation_id
        })],
        Vec::new(),
    )?;
    require_receipt(&restored, "executed")?;
    let after_explicit_restore = clipboard_inventory(&seat)?;
    check(before == after_explicit_restore, named::RESTORED);
    write_stage(&options.evidence_directory, "explicit_restore_verified")?;

    let unpreservable_mime = "application/x-waldo-unpreservable";
    let unpreservable_expected = evidence_for(&[(unpreservable_mime, &over_maximum)])?;
    let mut unpreservable_owner = ChildGuard::spawn(
        Command::new("wl-copy")
            .args([
                "--foreground",
                "--seat",
                &seat,
                "--type",
                unpreservable_mime,
            ])
            .stdin(Stdio::piped())
            .stderr(Stdio::inherit()),
    )?;
    unpreservable_owner
        .child
        .stdin
        .take()
        .ok_or("wl-copy did not expose standard input")?
        .write_all(&over_maximum)?;
    wait_for_clipboard(&seat, &unpreservable_expected)?;
    let before_unpreservable = wait_for_fixture(&state_path, |_| true)?;
    let unpreservable_observation = observe_accessibility(
        &mut harness.mcp,
        &output_id,
        &before_unpreservable.destination_title,
        &options.evidence_directory,
        "clipboard-unpreservable",
    )?;
    let refused_payload = format!("unpreservable-{:x}", options.seed);
    generated_payloads.push(refused_payload.as_bytes().to_vec());
    let unpreservable = act(
        &mut harness.mcp,
        unpreservable_observation.id,
        vec![json!({
            "type": "text",
            "text": refused_payload,
            "route": "clipboard_paste"
        })],
        Vec::new(),
    )?;
    check(
        refused_as_unpreservable(
            first_status(&unpreservable),
            first_error_code(&unpreservable).as_deref(),
        ),
        named::UNPRESERVABLE_REFUSED,
    );
    thread::sleep(Duration::from_millis(100));
    let after_unpreservable = wait_for_fixture(&state_path, |_| true)?;
    let unpreservable_sent_no_keys =
        before_unpreservable.key_chords == after_unpreservable.key_chords;
    check(unpreservable_sent_no_keys, named::UNPRESERVABLE_NO_KEYS);
    let unpreservable_left_alone = clipboard_inventory(&seat)? == unpreservable_expected;
    check(unpreservable_left_alone, named::UNPRESERVABLE_KEPT);
    unpreservable_owner.terminate_checked()?;
    holder.restore()?;
    wait_for_clipboard(&seat, &before)?;
    write_stage(
        &options.evidence_directory,
        "unpreservable_offer_refused_before_mutation",
    )?;

    let mut text_routes = Vec::new();
    for (index, scenario) in ["accept", "rejected", "unchanged", "blocked"]
        .into_iter()
        .enumerate()
    {
        let payload = format!("route-{scenario}-{:x}-{}", options.seed, index);
        generated_payloads.push(payload.as_bytes().to_vec());
        let expected_digest = crate::digest::sha256_bytes(payload.as_bytes())?;
        set_control(&control_path, index as u64 + 1, scenario, &expected_digest)?;
        let configured = wait_for_fixture(&state_path, |state| {
            state.control_sequence == index as u64 + 1 && state.scenario == scenario
        })?;
        let observed = observe_accessibility(
            &mut harness.mcp,
            &output_id,
            &configured.destination_title,
            &options.evidence_directory,
            &format!("clipboard-route-{scenario}"),
        )?;
        let status_handle =
            accessibility_handle_with_role(&observed, "Destination digest matched", "checkbox")?;
        let response = act(
            &mut harness.mcp,
            observed.id,
            vec![json!({
                "type": "text",
                "text": payload,
                "route": "clipboard_paste"
            })],
            vec![json!({
                "type": "element_state",
                "element": status_handle,
                "state": "checked",
                "present": true
            })],
        )?;
        let action = format!("the paste into the {scenario} field");
        let final_state = reached(&action, &response, || {
            wait_for_fixture(&state_path, |state| {
                state.control_sequence == index as u64 + 1
                    && state.key_chords > configured.key_chords
            })
        })?;
        let application_outcome = application_outcome(&response);
        let evidence = TextRouteEvidence {
            scenario: scenario.into(),
            receipt_status: first_status(&response).into(),
            route: first_route(&response),
            successful_application_outcome: application_outcome == "completed",
            application_outcome,
            destination_digest_matched: final_state.digest_matches,
            key_chords: final_state.key_chords - configured.key_chords,
            insert_attempts: final_state.insert_attempts - configured.insert_attempts,
        };
        if scenario == "accept" {
            check(evidence.delivered(), named::TEXT_DELIVERED);
        } else if let Some(contradiction) = negative_case_contradiction(
            &evidence.receipt_status,
            &evidence.application_outcome,
            evidence.destination_digest_matched,
        ) {
            let problem = format!("{scenario} destination: {contradiction}");
            check(false, &problem);
            problems.push(problem);
        }
        text_routes.push(evidence);
    }
    write_stage(&options.evidence_directory, "text_routes_verified")?;
    let cancellation_before = clipboard_inventory(&seat)?;
    let cancellation_observation = observe_without_accessibility(
        &mut harness.mcp,
        &output_id,
        &initial_fixture.destination_title,
        &options.evidence_directory,
        "clipboard-cancellation",
    )?;
    let cancellation_guard = act(
        &mut harness.mcp,
        cancellation_observation.id,
        vec![json!({"type": "clipboard_preserve"})],
        Vec::new(),
    )?;
    require_receipt(&cancellation_guard, "executed")?;
    let cancelled_payload = format!("cancelled-{:x}", options.seed);
    generated_payloads.push(cancelled_payload.as_bytes().to_vec());
    let cancelled_digest = crate::digest::sha256_bytes(cancelled_payload.as_bytes())?;
    set_control(&control_path, 10, "blocked", &cancelled_digest)?;
    let configured = wait_for_fixture(&state_path, |state| state.control_sequence == 10)?;
    let observed = observe_accessibility(
        &mut harness.mcp,
        &output_id,
        &configured.destination_title,
        &options.evidence_directory,
        "clipboard-cancellation-ready",
    )?;
    let status_handle =
        accessibility_handle_with_role(&observed, "Destination digest matched", "checkbox")?;
    let act_id = harness.mcp.send(
        "tools/call",
        json!({
            "name": "act",
            "arguments": {
                "observation_id": observed.id,
                "actions": [{
                    "type": "text",
                    "text": cancelled_payload,
                    "route": "clipboard_paste"
                }],
                "verification": [{
                    "type": "element_state",
                    "element": status_handle,
                    "state": "checked",
                    "present": true
                }]
            }
        }),
    )?;
    let _ = wait_for_fixture(&state_path, |state| {
        state.control_sequence == 10 && state.key_chords > configured.key_chords
    })?;
    let stop_id = harness
        .mcp
        .send("tools/call", json!({"name": "stop", "arguments": {}}))?;
    let stop_response = harness
        .mcp
        .receive(stop_id, Duration::from_secs(10))?
        .ok_or("cancel Stop exceeded verifier deadline")?;
    check_stop_response(&stop_response)
        .map_err(|error| format!("cancellation cleanup: {error}"))?;
    let cancelled = harness
        .mcp
        .receive(act_id, Duration::from_secs(10))?
        .ok_or("cancelled Act exceeded verifier deadline")?;
    check(
        first_error_code(&cancelled).as_deref() == Some("cancelled"),
        named::STOP_IN_TIME,
    );
    let cancellation_state = wait_for_fixture(&state_path, |state| state.control_sequence == 10)?;
    let exact_after_cancellation = clipboard_inventory(&seat)? == cancellation_before;
    check(exact_after_cancellation, named::CANCELLED_EXACT);
    let cancellation_outcome = application_outcome(&cancelled);
    if let Some(contradiction) = negative_case_contradiction(
        first_status(&cancelled),
        &cancellation_outcome,
        cancellation_state.digest_matches,
    ) {
        let problem = format!("cancelled destination: {contradiction}");
        check(false, &problem);
        problems.push(problem);
    }
    write_stage(&options.evidence_directory, "cancellation_cleanup_verified")?;

    holder.restore()?;
    wait_for_clipboard(&seat, &before)?;
    let success_payload = format!("cleanup-success-{:x}", options.seed).into_bytes();
    let failure_payload = format!("cleanup-failure-{:x}", options.seed).into_bytes();
    let disconnect_payload = format!("cleanup-disconnect-{:x}", options.seed).into_bytes();
    generated_payloads.extend([
        success_payload.clone(),
        failure_payload.clone(),
        disconnect_payload.clone(),
    ]);
    let runtime = harness.runtime_directory().to_path_buf();
    let cleanup = CleanupContext {
        directory: &options.evidence_directory,
        mcp_binary: &options.mcp,
        runtime: &runtime,
        wl_paste: Path::new(WL_PASTE),
        output_id: &output_id,
        fixture_title: &initial_fixture.destination_title,
        seat: &seat,
        baseline: &before,
    };
    let mut exact_after = [true; 3];
    for (exact, (label, payload, exit)) in exact_after.iter_mut().zip([
        ("success", &success_payload, CleanupExit::StopAfterSuccess),
        ("failure", &failure_payload, CleanupExit::StopAfterFailure),
        ("disconnect", &disconnect_payload, CleanupExit::Disconnect),
    ]) {
        if let Err(error) = cleanup.exercise(&mut harness.mcp, label, payload, exit) {
            *exact = false;
            let problem = format!("the {label} clean-up: {error}");
            check(false, &problem);
            problems.push(problem);
            // The next one starts from the clipboard this should have left.
            holder.restore()?;
            wait_for_clipboard(&seat, &before)?;
        }
    }
    let [
        exact_after_success,
        exact_after_failure,
        exact_after_disconnect,
    ] = exact_after;

    let keep_html = format!("<i>kept-{:x}</i>", options.seed);
    let keep_plain = format!("kept-{:x}", options.seed);
    generated_payloads.extend([
        keep_html.as_bytes().to_vec(),
        keep_plain.as_bytes().to_vec(),
    ]);
    let keep_expected = evidence_for(&[
        ("text/html", keep_html.as_bytes()),
        ("text/plain", keep_plain.as_bytes()),
    ])?;
    let keep_observation = observe_without_accessibility(
        &mut harness.mcp,
        &output_id,
        &initial_fixture.destination_title,
        &options.evidence_directory,
        "clipboard-keep",
    )?;
    let mut keep_observation_id = keep_observation.id;
    let keep_guard = act_chained(
        &mut harness.mcp,
        &mut keep_observation_id,
        vec![json!({"type": "clipboard_preserve"})],
        Vec::new(),
    )?;
    require_receipt(&keep_guard, "executed")?;
    let keep_id = first_output(&keep_guard)["preservation_id"]
        .as_u64()
        .ok_or("ClipboardPreserve returned no preservation id for Keep")?;
    let keep_write = act_chained(
        &mut harness.mcp,
        &mut keep_observation_id,
        vec![clipboard_offer(&[
            ("text/html", keep_html.as_bytes()),
            ("text/plain", keep_plain.as_bytes()),
        ])],
        Vec::new(),
    )?;
    require_receipt(&keep_write, "executed")?;
    let kept = act_chained(
        &mut harness.mcp,
        &mut keep_observation_id,
        vec![json!({
            "type": "clipboard_keep",
            "preservation_id": keep_id
        })],
        Vec::new(),
    )?;
    require_receipt(&kept, "executed")?;
    let exact_before_keep_cleanup = clipboard_inventory(&seat)? == keep_expected;
    check(exact_before_keep_cleanup, named::KEPT_EXACT);
    let repeated_keep = act_chained(
        &mut harness.mcp,
        &mut keep_observation_id,
        vec![json!({
            "type": "clipboard_keep",
            "preservation_id": keep_id
        })],
        Vec::new(),
    )?;
    let repeated_keep_failed_without_mutation =
        first_refused_with(&repeated_keep, "invalid_request")
            && clipboard_inventory(&seat)? == keep_expected;
    check(repeated_keep_failed_without_mutation, named::KEEP_ONCE);
    let restore_after_keep = act_chained(
        &mut harness.mcp,
        &mut keep_observation_id,
        vec![json!({
            "type": "clipboard_restore",
            "preservation_id": keep_id
        })],
        Vec::new(),
    )?;
    let restore_after_keep_failed_without_mutation =
        first_refused_with(&restore_after_keep, "invalid_request")
            && clipboard_inventory(&seat)? == keep_expected;
    check(
        restore_after_keep_failed_without_mutation,
        named::NO_RESTORE_AFTER_KEEP,
    );
    let keep_cleanup: Result<(), Box<dyn std::error::Error>> = require_stop(&mut harness.mcp)
        .map_err(|error| format!("Keep cleanup: {error}").into())
        .and_then(|()| {
            wait_for_clipboard(&seat, &keep_expected)
                .map_err(|error| format!("checking the kept clipboard after Stop: {error}").into())
        });
    if keep_cleanup.is_ok() {
        write_stage(&options.evidence_directory, "keep_cleanup_verified")?;
    }

    let restoration = holder
        .restore()
        .and_then(|()| wait_for_clipboard(&seat, &before))
        .and_then(|()| holder.finish());
    let teardown = every_step(&[
        ("ending the fixture", failure(&fixture.terminate_checked())),
        ("removing its private files", failure(&transient.remove())),
    ]);
    let summary = ClipboardSummary {
        atomic_offer: AtomicOfferEvidence {
            advertised_mime_order: advertised_atomic_order,
            requested_order_preserved,
            representations: atomic_round_trip,
            invalid_mime_refused_without_mutation: invalid_refused,
        },
        direct_values: DirectValueEvidence {
            utf8_exact,
            nul_binary_exact,
            empty_exact,
            maximum_exact,
            over_maximum_refused_without_mutation: over_refused,
        },
        preservation: PreservationEvidence {
            before: before.clone(),
            after_explicit_restore: after_explicit_restore.clone(),
            external_source_copy_consumed: copied_state.copy_count >= 1,
            masked_destination_digest_matched: paste_reached_masked_field,
            submission_accepted,
            paste_application_outcome: application_outcome(&pasted),
            submit_application_outcome: application_outcome(&submitted),
            exact_after_explicit_restore: before == after_explicit_restore,
        },
        unpreservable_prior_offer: UnpreservableOfferEvidence {
            receipt_status: first_status(&unpreservable).into(),
            error_code: first_error_code(&unpreservable),
            key_chords_unchanged: unpreservable_sent_no_keys,
            clipboard_unchanged: unpreservable_left_alone,
        },
        text_routes,
        cancellation: CancellationEvidence {
            receipt_status: first_status(&cancelled).into(),
            error_code: first_error_code(&cancelled),
            application_outcome: cancellation_outcome,
            stop_released_session:
                stop_response["result"]["structuredContent"]["result"]["released_sessions"]
                    .as_array()
                    .is_some_and(|released| !released.is_empty()),
            destination_digest_matched: cancellation_state.digest_matches,
            exact_after_cleanup: exact_after_cancellation,
        },
        cleanup: CleanupEvidence {
            exact_after_success,
            exact_after_failure,
            exact_after_disconnect,
        },
        keep: KeepEvidence {
            exact_before_cleanup: exact_before_keep_cleanup,
            exact_after_cleanup: keep_cleanup.is_ok(),
            cleanup_error: keep_cleanup.as_ref().err().map(ToString::to_string),
            original_inventory_restored: restoration.is_ok(),
            restoration_error: failure(&restoration),
            repeated_keep_failed_without_mutation,
            restore_after_keep_failed_without_mutation,
        },
        problems,
        // Filled in once the controller has ended and the evidence is whole.
        controller_socket_removed: false,
        teardown_error: failure(&teardown),
        privacy_scan: PrivacyScan {
            files_scanned: 0,
            leaks: Vec::new(),
        },
        generated_payload_leaks: 0,
        sensitive_payloads_retained: false,
    };
    Ok((summary, generated_payloads))
}

enum CleanupExit {
    StopAfterSuccess,
    StopAfterFailure,
    Disconnect,
}

struct CleanupContext<'a> {
    directory: &'a Path,
    mcp_binary: &'a Path,
    runtime: &'a Path,
    wl_paste: &'a Path,
    output_id: &'a str,
    fixture_title: &'a str,
    seat: &'a str,
    baseline: &'a [RepresentationEvidence],
}

impl CleanupContext<'_> {
    fn exercise(
        &self,
        mcp: &mut McpClient,
        label: &str,
        payload: &[u8],
        exit: CleanupExit,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let observation = observe_without_accessibility(
            mcp,
            self.output_id,
            self.fixture_title,
            self.directory,
            &format!("clipboard-cleanup-{label}"),
        )?;
        self.guarded(mcp, observation.id, label, payload, exit)
    }

    /// Changes a preserved clipboard, ends the session by `exit` and requires
    /// the clipboard to be given back, ending it even where a check failed.
    fn guarded(
        &self,
        mcp: &mut McpClient,
        mut observation_id: u64,
        label: &str,
        payload: &[u8],
        exit: CleanupExit,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let checks = (|| {
            let preserve = act_chained(
                mcp,
                &mut observation_id,
                vec![json!({"type": "clipboard_preserve"})],
                Vec::new(),
            )?;
            require_receipt(&preserve, "executed")?;
            let mime_type = format!("application/x-waldo-cleanup-{label}");
            let write = act_chained(
                mcp,
                &mut observation_id,
                vec![clipboard_write(&mime_type, payload)],
                Vec::new(),
            )?;
            require_receipt(&write, "executed")?;
            let provisional = evidence_for(&[(mime_type.as_str(), payload)])?;
            self.wait_for(&provisional)?;

            match exit {
                CleanupExit::StopAfterSuccess => {
                    let read = act_chained(
                        mcp,
                        &mut observation_id,
                        vec![json!({"type": "clipboard_read", "mime_type": mime_type})],
                        Vec::new(),
                    )?;
                    require_receipt(&read, "executed")?;
                }
                CleanupExit::StopAfterFailure => {
                    let failed = act_chained(
                        mcp,
                        &mut observation_id,
                        // A valid read for a type the provisional offer does not have.
                        vec![json!({
                            "type": "clipboard_read",
                            "mime_type": "application/x-waldo-absent"
                        })],
                        Vec::new(),
                    )?;
                    let failure = result(&failed);
                    if first_status(&failed) != "failed"
                        || failure["stop_reason"] != "execution_failed"
                        || failure["receipts"][0]["error"]["code"] != "backend_failure"
                    {
                        return Err("guarded read did not fail during clipboard execution".into());
                    }
                    if self.inventory()? != provisional {
                        return Err(
                            "failed guarded action changed the provisional clipboard".into()
                        );
                    }
                }
                CleanupExit::Disconnect => {}
            }
            Ok(())
        })();

        after_checks(checks, "clipboard session cleanup", || {
            match exit {
                CleanupExit::StopAfterSuccess | CleanupExit::StopAfterFailure => require_stop(mcp)?,
                CleanupExit::Disconnect => mcp.restart(self.mcp_binary, self.runtime)?,
            }
            self.wait_for(self.baseline)
        })?;
        write_stage(self.directory, &format!("{label}_cleanup_verified"))
    }

    fn inventory(&self) -> Result<Vec<RepresentationEvidence>, Box<dyn std::error::Error>> {
        clipboard_inventory_with(self.wl_paste, self.seat, Instant::now() + CLIPBOARD_LIMIT)
    }

    fn wait_for(
        &self,
        expected: &[RepresentationEvidence],
    ) -> Result<(), Box<dyn std::error::Error>> {
        wait_for_clipboard_with(self.wl_paste, self.seat, expected)
    }
}

fn act(
    mcp: &mut McpClient,
    observation_id: u64,
    actions: Vec<Value>,
    verification: Vec<Value>,
) -> Result<Value, Box<dyn std::error::Error>> {
    Ok(mcp
        .call_with_timeout(
            "tools/call",
            json!({
                "name": "act",
                "arguments": {
                    "observation_id": observation_id,
                    "actions": actions,
                    "verification": verification
                }
            }),
            Duration::from_secs(30),
        )?
        .ok_or("clipboard Act exceeded verifier deadline")?)
}

fn act_chained(
    mcp: &mut McpClient,
    observation_id: &mut u64,
    actions: Vec<Value>,
    verification: Vec<Value>,
) -> Result<Value, Box<dyn std::error::Error>> {
    let response = act(mcp, *observation_id, actions, verification)?;
    if let Some(next) = result(&response)["observation"]["id"].as_u64() {
        *observation_id = next;
    }
    Ok(response)
}

fn act_chained_retry_focus_once(
    mcp: &mut McpClient,
    observation_id: &mut u64,
    actions: Vec<Value>,
    verification: Vec<Value>,
    output_id: &str,
    fixture_title: &str,
    evidence_directory: &Path,
) -> Result<Value, Box<dyn std::error::Error>> {
    let response = act_chained(mcp, observation_id, actions.clone(), verification.clone())?;
    if !is_pre_dispatch_focus_changed(&response) {
        return Ok(response);
    }

    let observation = observe_without_accessibility(
        mcp,
        output_id,
        fixture_title,
        evidence_directory,
        "clipboard-focus-reground",
    )?;
    *observation_id = observation.id;
    act_chained(mcp, observation_id, actions, verification)
}

fn is_invalid_request(response: &Value) -> bool {
    response["result"]["isError"] == true
        && response["result"]["structuredContent"]["error"]["code"] == "invalid_request"
        && result(response)["receipts"].is_null()
}

fn is_pre_dispatch_focus_changed(response: &Value) -> bool {
    response["result"]["isError"].as_bool() == Some(true)
        && response["result"]["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|item| item["text"].as_str())
            .any(|text| text.split_once(':').map(|(code, _)| code) == Some("focus_changed"))
}

fn clipboard_offer(representations: &[(&str, &[u8])]) -> Value {
    json!({
        "type": "clipboard_write_offer",
        "representations": representations.iter().map(|(mime_type, data)| json!({
            "mime_type": mime_type,
            "data_base64": BASE64.encode(data)
        })).collect::<Vec<_>>()
    })
}

fn clipboard_write(mime_type: &str, data: &[u8]) -> Value {
    json!({
        "type": "clipboard_write",
        "mime_type": mime_type,
        "data_base64": BASE64.encode(data)
    })
}

fn write_and_read(
    mcp: &mut McpClient,
    observation_id: &mut u64,
    mime_type: &str,
    data: &[u8],
) -> Result<bool, Box<dyn std::error::Error>> {
    Ok(write_and_read_digest(mcp, observation_id, mime_type, data)?
        == crate::digest::sha256_bytes(data)?)
}

fn write_and_read_digest(
    mcp: &mut McpClient,
    observation_id: &mut u64,
    mime_type: &str,
    data: &[u8],
) -> Result<String, Box<dyn std::error::Error>> {
    let response = act_chained(
        mcp,
        observation_id,
        vec![clipboard_write(mime_type, data)],
        Vec::new(),
    )?;
    require_receipt(&response, "executed")?;
    read_digest(mcp, observation_id, mime_type)
}

fn read_digest(
    mcp: &mut McpClient,
    observation_id: &mut u64,
    mime_type: &str,
) -> Result<String, Box<dyn std::error::Error>> {
    let response = act_chained(
        mcp,
        observation_id,
        vec![json!({"type": "clipboard_read", "mime_type": mime_type})],
        Vec::new(),
    )?;
    require_receipt(&response, "executed")?;
    let data = BASE64.decode(
        first_output(&response)["data_base64"]
            .as_str()
            .ok_or("ClipboardRead returned no base64 data")?,
    )?;
    crate::digest::sha256_bytes(&data)
}

fn read_representations(
    mcp: &mut McpClient,
    observation_id: &mut u64,
    mime_types: &[&str],
) -> Result<Vec<RepresentationEvidence>, Box<dyn std::error::Error>> {
    let mut evidence = Vec::new();
    for mime_type in mime_types {
        let response = act_chained(
            mcp,
            observation_id,
            vec![json!({"type": "clipboard_read", "mime_type": mime_type})],
            Vec::new(),
        )?;
        require_receipt(&response, "executed")?;
        let data = BASE64.decode(
            first_output(&response)["data_base64"]
                .as_str()
                .ok_or("ClipboardRead returned no base64 data")?,
        )?;
        evidence.push(RepresentationEvidence {
            mime_type: (*mime_type).into(),
            bytes: data.len(),
            sha256: crate::digest::sha256_bytes(&data)?,
        });
    }
    Ok(evidence)
}

const WL_PASTE: &str = "wl-paste";

fn clipboard_inventory(
    seat: &str,
) -> Result<Vec<RepresentationEvidence>, Box<dyn std::error::Error>> {
    clipboard_inventory_with(Path::new(WL_PASTE), seat, Instant::now() + CLIPBOARD_LIMIT)
}

/// Reads the clipboard through a program that is not Waldo, giving up at
/// `deadline`: a compositor that has stopped answering holds wl-paste for
/// as long as it is left to wait.
fn clipboard_inventory_with(
    wl_paste: &Path,
    seat: &str,
    deadline: Instant,
) -> Result<Vec<RepresentationEvidence>, Box<dyn std::error::Error>> {
    let remaining = || deadline.saturating_duration_since(Instant::now());
    // wl-paste --list-types reads the offer metadata without requesting a
    // payload. Its no-selection diagnostic is distinct from other failures.
    let listed = output_within(
        Command::new(wl_paste)
            .env("LC_ALL", "C")
            .args(["--seat", seat, "--list-types"]),
        remaining(),
    )
    .map_err(|error| format!("could not run {} --list-types: {error}", wl_paste.display()))?;
    if !listed.status.success() {
        let stderr = String::from_utf8_lossy(&listed.stderr);
        if listed.status.code() == Some(1)
            && listed.stdout.is_empty()
            && stderr.trim() == "Nothing is copied"
        {
            return Ok(Vec::new());
        }
        return Err(format!(
            "wl-paste --list-types failed ({}): {}",
            listed.status,
            stderr.trim()
        )
        .into());
    }
    if listed.stdout.is_empty() {
        return Err("wl-paste --list-types advertised no MIME types for the selection".into());
    }
    let mut evidence = Vec::new();
    for mime_type in String::from_utf8(listed.stdout)?.lines() {
        let output = output_within(
            Command::new(wl_paste).args(["--seat", seat, "--no-newline", "--type", mime_type]),
            remaining(),
        )
        .map_err(|error| format!("wl-paste did not read MIME {mime_type:?}: {error}"))?;
        if !output.status.success() {
            return Err(format!("wl-paste failed for advertised MIME {mime_type:?}").into());
        }
        evidence.push(RepresentationEvidence {
            mime_type: mime_type.into(),
            bytes: output.stdout.len(),
            sha256: crate::digest::sha256_bytes(&output.stdout)?,
        });
    }
    Ok(evidence)
}

fn wait_for_clipboard(
    seat: &str,
    expected: &[RepresentationEvidence],
) -> Result<(), Box<dyn std::error::Error>> {
    wait_for_clipboard_with(Path::new(WL_PASTE), seat, expected)
}

fn wait_for_clipboard_with(
    wl_paste: &Path,
    seat: &str,
    expected: &[RepresentationEvidence],
) -> Result<(), Box<dyn std::error::Error>> {
    let deadline = Instant::now() + CLIPBOARD_LIMIT;
    loop {
        if clipboard_inventory_with(wl_paste, seat, deadline)? == expected {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err("timed out waiting for the expected clipboard inventory".into());
        }
        thread::sleep(Duration::from_millis(25));
    }
}

fn evidence_for(
    representations: &[(&str, &[u8])],
) -> Result<Vec<RepresentationEvidence>, Box<dyn std::error::Error>> {
    representations
        .iter()
        .map(|(mime_type, data)| {
            Ok(RepresentationEvidence {
                mime_type: (*mime_type).into(),
                bytes: data.len(),
                sha256: crate::digest::sha256_bytes(data)?,
            })
        })
        .collect()
}

fn result(response: &Value) -> &Value {
    &response["result"]["structuredContent"]["result"]
}

fn first_status(response: &Value) -> &str {
    result(response)["receipts"][0]["status"]
        .as_str()
        .unwrap_or("missing")
}

fn first_error_code(response: &Value) -> Option<String> {
    result(response)["receipts"][0]["error"]["code"]
        .as_str()
        .map(str::to_owned)
}

/// Whether the first action failed for this reason and no other.
fn first_refused_with(response: &Value, code: &str) -> bool {
    first_status(response) == "failed" && first_error_code(response).as_deref() == Some(code)
}

fn first_route(response: &Value) -> Option<String> {
    result(response)["receipts"][0]["route"]
        .as_str()
        .map(str::to_owned)
}

fn first_output(response: &Value) -> &Value {
    &result(response)["receipts"][0]["output"]
}

fn application_outcome(response: &Value) -> String {
    result(response)["application_outcome"]
        .as_str()
        .unwrap_or("missing")
        .into()
}

fn accepted_application_outcome(outcome: &str) -> bool {
    matches!(outcome, "completed" | "inconclusive")
}

/// The masked field hides its value from Waldo. The fixture's digest
/// independently confirms delivery while Waldo reports it as indeterminate.
fn masked_paste_delivered(
    receipt_status: &str,
    route: Option<&str>,
    application_outcome: &str,
    destination_digest_matched: bool,
) -> bool {
    receipt_status == "indeterminate"
        && route == Some("clipboard_paste")
        && accepted_application_outcome(application_outcome)
        && destination_digest_matched
}

/// What is wrong with a case whose destination must not receive the text:
/// a malformed response, a claimed completion, or a destination that did
/// receive the expected text after all.
fn negative_case_contradiction(
    receipt_status: &str,
    application_outcome: &str,
    destination_digest_matched: bool,
) -> Option<&'static str> {
    if !matches!(
        receipt_status,
        "executed" | "failed" | "indeterminate" | "not_executed"
    ) {
        return Some("the response carried no receipt status");
    }
    if !matches!(application_outcome, "inconclusive" | "failed") {
        return Some("the application outcome was completed or missing");
    }
    if destination_digest_matched {
        return Some("the destination received the expected text");
    }
    None
}

fn require_receipt(response: &Value, expected: &str) -> Result<(), Box<dyn std::error::Error>> {
    if response["result"]["isError"].as_bool() == Some(true) {
        let why = act_failure(response, &Value::Null).unwrap_or_default();
        return Err(format!("Waldo MCP Act failed: {why}").into());
    }
    let actual = first_status(response);
    if actual == expected {
        Ok(())
    } else {
        Err(format!(
            "expected {expected} receipt, got {actual}: {}",
            result(response)
        )
        .into())
    }
}

fn set_control(
    path: &Path,
    sequence: u64,
    scenario: &str,
    expected_digest: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    write_json(
        path.to_owned(),
        &json!({
            "sequence": sequence,
            "scenario": scenario,
            "expected_digest": expected_digest
        }),
    )
}

fn write_stage(directory: &Path, stage: &str) -> Result<(), Box<dyn std::error::Error>> {
    write_json(
        directory.join("clipboard-stage.json"),
        &json!({"stage": stage, "payload_retained": false}),
    )
}

fn wait_for_fixture(
    path: &Path,
    predicate: impl Fn(&FixtureState) -> bool,
) -> Result<FixtureState, Box<dyn std::error::Error>> {
    Ok(crate::fixture_poll::poll_json(
        path,
        Duration::from_secs(8),
        Duration::from_millis(25),
        predicate,
    )?)
}

fn read_and_remove_secret(path: &Path) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let deadline = Instant::now() + Duration::from_secs(8);
    let secret = loop {
        match fs::read(path) {
            Ok(secret) if !secret.is_empty() => break secret,
            Ok(_) | Err(_) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(10));
            }
            Ok(_) => return Err("fixture secret handoff was empty".into()),
            Err(error) => return Err(format!("fixture secret handoff failed: {error}").into()),
        }
    };
    let mut file = fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(path)?;
    file.write_all(&vec![0; secret.len()])?;
    file.sync_all()?;
    drop(file);
    fs::remove_file(path)?;
    Ok(secret)
}

fn path_text(path: &Path) -> Result<&str, Box<dyn std::error::Error>> {
    path.to_str()
        .ok_or_else(|| format!("non-UTF-8 path: {}", path.display()).into())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{
        accepted_application_outcome, is_pre_dispatch_focus_changed, masked_paste_delivered,
        negative_case_contradiction, require_receipt,
    };

    #[test]
    fn accepted_consumer_truth_allows_conservative_completion_but_never_failure() {
        assert!(accepted_application_outcome("completed"));
        assert!(accepted_application_outcome("inconclusive"));
        assert!(!accepted_application_outcome("failed"));
        assert!(!accepted_application_outcome("missing"));
    }

    #[test]
    fn masked_paste_requires_an_indeterminate_receipt_and_a_matching_digest() {
        for (status, route, outcome, digest_matched, expected) in [
            (
                "indeterminate",
                Some("clipboard_paste"),
                "inconclusive",
                true,
                true,
            ),
            (
                "indeterminate",
                Some("clipboard_paste"),
                "inconclusive",
                false,
                false,
            ),
            (
                "executed",
                Some("clipboard_paste"),
                "completed",
                true,
                false,
            ),
            (
                "indeterminate",
                Some("virtual_keyboard"),
                "inconclusive",
                true,
                false,
            ),
            (
                "indeterminate",
                Some("clipboard_paste"),
                "failed",
                true,
                false,
            ),
        ] {
            assert_eq!(
                masked_paste_delivered(status, route, outcome, digest_matched),
                expected,
                "{status}, {route:?}, {outcome}, digest matched: {digest_matched}",
            );
        }
    }

    #[test]
    fn a_negative_case_must_be_well_formed_unfinished_and_undelivered() {
        assert_eq!(
            negative_case_contradiction("executed", "inconclusive", false),
            None
        );
        assert_eq!(negative_case_contradiction("failed", "failed", false), None);
        assert!(negative_case_contradiction("missing", "inconclusive", false).is_some());
        assert!(negative_case_contradiction("executed", "missing", false).is_some());
        assert!(negative_case_contradiction("executed", "completed", false).is_some());
        assert!(negative_case_contradiction("executed", "inconclusive", true).is_some());
    }

    #[test]
    fn tool_failures_surface_the_payload_free_mcp_error_text() {
        let response = json!({
            "result": {
                "isError": true,
                "content": [{
                    "type": "text",
                    "text": "stale_observation: grounding no longer matches"
                }]
            }
        });

        let error = require_receipt(&response, "executed").unwrap_err();
        assert!(error.to_string().contains("stale_observation"));
    }

    #[test]
    fn only_the_exact_pre_dispatch_focus_code_is_retryable() {
        let focus_changed = json!({
            "result": {
                "isError": true,
                "content": [{
                    "type": "text",
                    "text": "focus_changed: foreground focus changed after the cited observation"
                }]
            }
        });
        let indeterminate = json!({
            "result": {
                "isError": false,
                "structuredContent": {"result": {"receipts": [{
                    "status": "indeterminate",
                    "error": {"code": "focus_changed"}
                }]}}
            }
        });
        let similar_code = json!({
            "result": {
                "isError": true,
                "content": [{"type": "text", "text": "focus_changed_late: uncertain"}]
            }
        });

        assert!(is_pre_dispatch_focus_changed(&focus_changed));
        assert!(!is_pre_dispatch_focus_changed(&indeterminate));
        assert!(!is_pre_dispatch_focus_changed(&similar_code));
    }
}

#[cfg(test)]
#[path = "tests/transient_defaults.rs"]
mod transient_defaults;

#[cfg(test)]
#[path = "tests/clipboard_inventory.rs"]
mod inventory_tests;
