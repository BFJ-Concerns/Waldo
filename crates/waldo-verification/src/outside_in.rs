use std::{
    collections::{BTreeMap, VecDeque},
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{ChildStdin, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use image::{DynamicImage, GenericImageView, ImageFormat};
use niri_ipc::{Action as NiriAction, Request, Response, socket::Socket};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use waldo_protocol::{LogicalPoint, LogicalRect, StopResult};
use waldo_verification::{
    FixtureRect, PrivacyScan, PrivateRoot, TargetGrid, capture_niri_topology, scan_private_root,
};

use crate::{owned_process::ChildGuard, toolkit_fixtures::in_english};

/// The Query reply the coordinate circuits begin by saving.
pub(crate) const CAPABILITY_SNAPSHOT: &str = "capability-snapshot.json";

/// The longest path, in bytes, a Unix socket's address can hold.
const SOCKET_PATH_LIMIT: usize = 107;

/// Where the controller's socket goes under the runtime directory, which is
/// where the MCP server is told to find it.
const SOCKET_NAME: &str = "waldo/controller.sock";

/// Longer than any circuit, so that a clipboard given back after a client
/// disconnected was given back for the disconnection, and not because its
/// session had been idle.
const LEASE_IDLE_SECONDS: &str = "3600";

/// Labelled text that evidence must not hold.
pub(crate) type Payloads<'a> = &'a [(&'a str, &'a [u8])];

pub struct Options {
    pub evidence_directory: PathBuf,
    pub waldod: PathBuf,
    pub mcp: PathBuf,
    pub fixture: PathBuf,
    pub python: PathBuf,
    pub seed: u64,
}

#[derive(Debug, Serialize)]
pub struct OutsideInSummary {
    identity: IdentityEvidence,
    output_id: String,
    coordinate: CoordinateResult,
    delayed_completion: DelayedCompletionResult,
    continuous_completion: Option<ContinuousCompletionResult>,
    transparent_interception: Option<TransparentInterceptionResult>,
    contradictory_state: Option<ContradictoryStateResult>,
    /// What went wrong around the circuits' checks, such as a fixture that
    /// could not be ended or a circuit that could not be judged.
    circuit_errors: Vec<String>,
    controller_socket_removed: bool,
    teardown_error: Option<String>,
    privacy_scan: PrivacyScan,
    sensitive_payloads_retained: bool,
}

const PIXEL_PROVENANCE: &str = "delivered pixel provenance";
const EVENT_COORDINATE: &str = "event coordinate";

impl OutsideInSummary {
    /// Every check this run did not pass, including circuits it skipped; an
    /// empty list is the run's acceptance.
    pub fn failures(&self) -> Vec<String> {
        let mut failures = Vec::new();
        let mut require = |passed: bool, check: &str| {
            if !passed {
                failures.push(check.to_owned());
            }
        };
        require(
            self.coordinate.event_coordinate_outcome == "passed",
            EVENT_COORDINATE,
        );
        require(
            self.coordinate.delivered_pixel_provenance_outcome == "passed",
            PIXEL_PROVENANCE,
        );
        require(
            self.delayed_completion.outcome == "passed",
            &self.delayed_completion.told(),
        );
        match &self.continuous_completion {
            Some(result) => {
                require(result.outcome == "passed", &result.told());
                require(
                    result.stop_completed_within_limit,
                    "continuous completion Stop",
                );
            }
            None => require(false, "continuous completion (not judged)"),
        }
        match &self.transparent_interception {
            Some(result) => {
                require(result.outcome == "passed", &result.told());
                require(
                    result.stop_completed_within_limit,
                    "transparent interception Stop",
                );
                require(
                    result.service_healthy_after_stop,
                    "Query answered after the transparent interception Stop",
                );
            }
            None => require(
                false,
                "transparent interception (not judged: it or an earlier circuit failed)",
            ),
        }
        match &self.contradictory_state {
            Some(result) => {
                require(result.outcome == "passed", &result.told());
                require(
                    result.stop_completed_within_limit,
                    "contradictory state Stop",
                );
            }
            None => require(
                false,
                "contradictory state (not judged: it or an earlier circuit failed)",
            ),
        }
        require(self.controller_socket_removed, "controller socket removed");
        require(
            !self.sensitive_payloads_retained,
            "no sensitive payloads retained",
        );
        failures.extend(self.circuit_errors.iter().cloned());
        failures.extend(teardown_failure(self.teardown_error.as_deref()));
        failures
    }
}

#[derive(Debug, Serialize)]
pub struct AccessibilitySummary {
    identity: IdentityEvidence,
    #[serde(flatten)]
    findings: AccessibilityFindings,
    controller_socket_removed: bool,
    teardown_error: Option<String>,
    privacy_scan: PrivacyScan,
    sensitive_payloads_retained: bool,
}

/// How a summary's failures name a circuit that did not end cleanly.
fn teardown_failure(error: Option<&str>) -> Option<String> {
    error.map(|error| format!("circuit ended cleanly ({error})"))
}

/// What the accessibility fixture showed of each action.
#[derive(Debug, Serialize)]
struct AccessibilityFindings {
    invoke_reached_application: bool,
    set_text_reached_application: bool,
    focus_outcome: &'static str,
    focus_truthful: bool,
    set_value_identity_refresh_reached_application: bool,
    selection_reached_application: bool,
    stale_replacement_refused: bool,
    shared_title_limited_accessibility: bool,
}

impl AccessibilitySummary {
    /// Every check this run did not pass; an empty list is its acceptance.
    pub fn failures(&self) -> Vec<String> {
        [
            (
                self.findings.invoke_reached_application,
                "invoke reached the application",
            ),
            (
                self.findings.set_text_reached_application,
                "set text reached the application",
            ),
            (self.findings.focus_truthful, "focus reported truthfully"),
            (
                self.findings.set_value_identity_refresh_reached_application,
                "set value after identity refresh reached the application",
            ),
            (
                self.findings.selection_reached_application,
                "selection reached the application",
            ),
            (
                self.findings.stale_replacement_refused,
                "stale replacement refused",
            ),
            (
                self.findings.shared_title_limited_accessibility,
                "shared title leaves accessibility unavailable",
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
        .chain(teardown_failure(self.teardown_error.as_deref()))
        .collect()
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct IdentityEvidence {
    /// The commit checked out where the verifier ran. The binaries under
    /// test are identified by their own digests, not by this commit.
    checkout_commit: String,
    seed: u64,
    binaries: Vec<FileIdentity>,
    fixture: FileIdentity,
}

#[derive(Clone, Debug, Serialize)]
struct FileIdentity {
    path: PathBuf,
    sha256: String,
}

#[derive(Debug, Serialize)]
struct CoordinateResult {
    event_coordinate_outcome: &'static str,
    delivered_pixel_provenance_outcome: &'static str,
    model_image_pixels: PixelSize,
    source_pixels: PixelSize,
    target_model_pixel: Point,
    target_logical_point: FloatPoint,
    expected_cell: Cell,
    observed_cell: Cell,
    event_error_pixels: FloatPoint,
    action_target_expected_rgb: [u8; 3],
    action_target_actual_rgba: [u8; 4],
    provenance_sample_model_pixel: Point,
    provenance_expected_rgb: [u8; 3],
    provenance_actual_rgba: [u8; 4],
    action_target_was_locally_obscured: bool,
}

#[derive(Debug, Serialize)]
struct DelayedCompletionResult {
    outcome: &'static str,
    #[serde(flatten)]
    evidence: DelayedCompletionEvidence,
}

/// What the Act on the delayed grid said and showed, beside what the grid did.
/// The grid shows nothing of the click, so its first visible change is the
/// delayed one.
#[derive(Clone, Debug, Serialize)]
struct DelayedCompletionEvidence {
    product_stop_reason: Option<String>,
    act_trouble: Option<String>,
    application_outcome: Option<String>,
    frame_state: Option<String>,
    settle_deadline_reached: Option<bool>,
    click_reached_application: bool,
    wait_reported_change: bool,
    returned_before_application_change: bool,
    returned_image_was_pre_change: bool,
    returned_image_was_post_change: bool,
    later_image_was_post_change: bool,
    application_changed_after_response: bool,
}

impl DelayedCompletionResult {
    /// The check, its outcome and everything that kept it from passing.
    fn told(&self) -> String {
        format!(
            "delayed completion ({}: {})",
            self.outcome,
            self.evidence.shortfall().join("; ")
        )
    }
}

impl DelayedCompletionEvidence {
    fn shortfall(&self) -> Vec<String> {
        let mut missing: Vec<String> = [
            (
                self.click_reached_application,
                "the click did not reach the grid before the Act returned",
            ),
            (
                self.later_image_was_post_change,
                "a later picture did not show the grid changed",
            ),
            (self.wait_reported_change, "the wait reported no change"),
            (
                !self.returned_before_application_change,
                "the Act returned before the grid changed",
            ),
            (
                self.returned_image_was_post_change,
                "the Act returned no picture of the change",
            ),
        ]
        .into_iter()
        .filter(|(seen, _)| !seen)
        .map(|(_, what)| what.to_owned())
        .collect();
        missing.extend(self.act_trouble.clone());
        missing
    }

    /// Fails where the wait reported a change the returned picture lacks, or
    /// reported none though the grid had changed before the Act returned.
    fn outcome(&self) -> &'static str {
        if !self.click_reached_application || !self.later_image_was_post_change {
            // The grid did not do its part, or was not seen to.
            return "inconclusive";
        }
        let shown = self.returned_image_was_post_change && !self.returned_before_application_change;
        if self.wait_reported_change && shown && self.act_trouble.is_none() {
            "passed"
        } else if self.wait_reported_change || !self.returned_before_application_change {
            "failed"
        } else {
            "inconclusive"
        }
    }
}

#[cfg(test)]
#[test]
fn a_delayed_change_passes_only_where_the_wait_and_the_picture_both_show_it() {
    let shown = DelayedCompletionEvidence {
        product_stop_reason: Some("completed".into()),
        act_trouble: None,
        application_outcome: Some("inconclusive".into()),
        frame_state: Some("settled".into()),
        settle_deadline_reached: Some(false),
        click_reached_application: true,
        wait_reported_change: true,
        returned_before_application_change: false,
        returned_image_was_pre_change: false,
        returned_image_was_post_change: true,
        later_image_was_post_change: true,
        application_changed_after_response: false,
    };
    assert_eq!(shown.outcome(), "passed");
    assert!(shown.shortfall().is_empty());
    // What a wait that ran out leaves, the grid having changed meanwhile.
    let timed_out = DelayedCompletionEvidence {
        product_stop_reason: Some("wait_failed".into()),
        act_trouble: Some("the Act did not finish".into()),
        wait_reported_change: false,
        returned_image_was_post_change: false,
        ..shown.clone()
    };
    let told = DelayedCompletionResult {
        outcome: timed_out.outcome(),
        evidence: timed_out,
    }
    .told();
    assert_eq!(
        told,
        "delayed completion (failed: the wait reported no change; the Act returned no picture of \
         the change; the Act did not finish)"
    );
    let judged = |change: fn(&mut DelayedCompletionEvidence)| {
        let mut evidence = shown.clone();
        change(&mut evidence);
        evidence.outcome()
    };
    // The wait held before the grid had changed.
    let early = |evidence: &mut DelayedCompletionEvidence| {
        evidence.returned_before_application_change = true;
        evidence.returned_image_was_pre_change = true;
        evidence.returned_image_was_post_change = false;
        evidence.application_changed_after_response = true;
    };
    assert_eq!(judged(early), "failed");
    // The wait held, and the picture is from before the change.
    assert_eq!(
        judged(|evidence| {
            evidence.returned_image_was_pre_change = true;
            evidence.returned_image_was_post_change = false;
        }),
        "failed"
    );
    // The grid changed and the wait missed it.
    assert_eq!(
        judged(|evidence| evidence.wait_reported_change = false),
        "failed"
    );
    assert_eq!(
        judged(|evidence| evidence.act_trouble = Some("it stopped".into())),
        "failed"
    );
    // The grid itself did not do what the check rests on.
    assert_eq!(
        judged(|evidence| evidence.click_reached_application = false),
        "inconclusive"
    );
    assert_eq!(
        judged(|evidence| evidence.later_image_was_post_change = false),
        "inconclusive"
    );
}

#[derive(Debug, Serialize)]
struct ContinuousCompletionResult {
    outcome: &'static str,
    act_trouble: Option<String>,
    product_stop_reason: Option<String>,
    application_outcome: Option<String>,
    frame_state: Option<String>,
    settle_deadline_reached: Option<bool>,
    external_deadline_reached: bool,
    frames_at_response: u64,
    frames_after_probe: u64,
    independent_oracle_still_changing: bool,
    later_image_digest_changed: Option<bool>,
    stop_completed_within_limit: bool,
}

#[derive(Debug, Serialize)]
struct TransparentInterceptionResult {
    outcome: &'static str,
    act_trouble: Option<String>,
    act_external_deadline_reached: bool,
    receipt_status: Option<String>,
    application_outcome: Option<String>,
    frame_state: Option<String>,
    settle_deadline_reached: Option<bool>,
    target_clicks: u64,
    interceptor_clicks: u64,
    stop_completed_within_limit: bool,
    service_healthy_after_stop: bool,
}

#[derive(Debug, Serialize)]
struct ContradictoryStateResult {
    outcome: &'static str,
    act_trouble: Option<String>,
    act_external_deadline_reached: bool,
    receipt_status: Option<String>,
    application_outcome: Option<String>,
    verification_results: Option<[bool; 2]>,
    verification_agreement: Option<String>,
    fixture_clicks: u64,
    fixture_phase: u64,
    stop_completed_within_limit: bool,
}

/// What became of an Act that had not returned by the circuit's own limit.
const LATE_ACT: &str = "the Act did not return in time";

/// How a coordinate circuit's check is told: its outcome, what became of its
/// Act, and everything it expected and did not get.
fn told(
    check: &str,
    outcome: &str,
    deadline_reached: bool,
    act_trouble: Option<&str>,
    expected: &[(bool, String)],
) -> String {
    let mut parts = Vec::new();
    if deadline_reached {
        parts.push(LATE_ACT.to_owned());
    }
    parts.extend(act_trouble.map(str::to_owned));
    parts.extend(
        expected
            .iter()
            .filter(|(met, _)| !met)
            .map(|(_, actual)| actual.clone()),
    );
    format!("{check} ({outcome}: {})", parts.join("; "))
}

fn or_missing(value: Option<&str>) -> &str {
    value.unwrap_or("missing")
}

impl ContinuousCompletionResult {
    /// Each thing the check asks for, with how to tell its absence.
    fn expected(&self) -> [(bool, String); 4] {
        let outcome = self.application_outcome.as_deref();
        let frame = self.frame_state.as_deref();
        [
            (
                outcome == Some("inconclusive"),
                format!("the application outcome was {}", or_missing(outcome)),
            ),
            (
                frame == Some("changing"),
                format!("the frame state was {}", or_missing(frame)),
            ),
            (
                self.settle_deadline_reached == Some(true),
                "the settle deadline was not reached".to_owned(),
            ),
            (
                self.independent_oracle_still_changing,
                "the grid did not go on changing after a click".to_owned(),
            ),
        ]
    }

    fn told(&self) -> String {
        told(
            "continuous completion",
            self.outcome,
            self.external_deadline_reached,
            self.act_trouble.as_deref(),
            &self.expected(),
        )
    }
}

impl TransparentInterceptionResult {
    /// Each thing the check asks for, with how to tell its absence.
    fn expected(&self) -> [(bool, String); 4] {
        let receipt = self.receipt_status.as_deref();
        let outcome = self.application_outcome.as_deref();
        [
            (
                receipt == Some("executed"),
                format!("the click's receipt was {}", or_missing(receipt)),
            ),
            (
                outcome == Some("inconclusive"),
                format!("the application outcome was {}", or_missing(outcome)),
            ),
            (
                self.target_clicks == 0,
                format!("{} clicks reached the covered target", self.target_clicks),
            ),
            (
                self.interceptor_clicks == 1,
                format!(
                    "{} clicks reached the window over it, not 1",
                    self.interceptor_clicks
                ),
            ),
        ]
    }

    fn told(&self) -> String {
        told(
            "transparent interception",
            self.outcome,
            self.act_external_deadline_reached,
            self.act_trouble.as_deref(),
            &self.expected(),
        )
    }
}

impl ContradictoryStateResult {
    /// Each thing the check asks for, with how to tell its absence.
    fn expected(&self) -> [(bool, String); 6] {
        let receipt = self.receipt_status.as_deref();
        let outcome = self.application_outcome.as_deref();
        let agreement = self.verification_agreement.as_deref();
        [
            (
                receipt == Some("executed"),
                format!("the click's receipt was {}", or_missing(receipt)),
            ),
            (
                outcome == Some("inconclusive"),
                format!("the application outcome was {}", or_missing(outcome)),
            ),
            (
                self.verification_results == Some([true, false]),
                format!(
                    "the verification results were {:?}, not true then false",
                    self.verification_results
                ),
            ),
            (
                agreement == Some("contradictory"),
                format!("the verification agreement was {}", or_missing(agreement)),
            ),
            (
                self.fixture_clicks == 1,
                format!("{} clicks reached the grid, not 1", self.fixture_clicks),
            ),
            (
                self.fixture_phase >= 1,
                "the grid did not change after the click".to_owned(),
            ),
        ]
    }

    fn told(&self) -> String {
        told(
            "contradictory state",
            self.outcome,
            self.act_external_deadline_reached,
            self.act_trouble.as_deref(),
            &self.expected(),
        )
    }
}

/// `passed` where the Act came back whole and everything expected was there.
fn verdict(act_trouble: Option<&String>, expected: &[(bool, String)]) -> &'static str {
    if act_trouble.is_none() && expected.iter().all(|(met, _)| *met) {
        "passed"
    } else {
        "failed"
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
struct PixelSize {
    width: u32,
    height: u32,
}

#[derive(Clone, Copy, Debug, Serialize)]
struct Point {
    x: u32,
    y: u32,
}

#[derive(Clone, Copy, Debug, Serialize)]
struct FloatPoint {
    x: f64,
    y: f64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
struct Cell {
    column: u32,
    row: u32,
}

#[derive(Debug, Deserialize)]
struct FixtureState {
    phase: u64,
    click_count: u64,
    #[serde(default)]
    interceptor_count: u64,
    frame_count: u64,
    width: u32,
    height: u32,
    cells: Vec<FixtureCell>,
}

#[derive(Debug, Deserialize)]
struct FixtureCell {
    column: u32,
    row: u32,
    rgb: [u8; 3],
}

#[derive(Debug, Deserialize)]
struct FixtureEvent {
    kind: String,
    recorded_at_unix_ns: u128,
    x: f64,
    y: f64,
    column: u32,
    row: u32,
}

pub(crate) struct ToolObservation {
    pub(crate) id: u64,
    pub(crate) source: Value,
    source_pixels: PixelSize,
    model_pixels: PixelSize,
    logical_origin: FloatPoint,
    logical_width: f64,
    logical_height: f64,
    image: DynamicImage,
    image_digest: String,
    pub(crate) accessibility: Vec<Value>,
}

#[cfg(test)]
impl ToolObservation {
    /// An observation delivering `image` as its model image, covering the
    /// desktop's logical rectangle at `origin` of `size`.
    pub(crate) fn of_image(image: image::RgbaImage, origin: (f64, f64), size: (f64, f64)) -> Self {
        let (width, height) = image.dimensions();
        Self {
            id: 1,
            source: Value::Null,
            source_pixels: PixelSize { width, height },
            model_pixels: PixelSize { width, height },
            logical_origin: FloatPoint {
                x: origin.0,
                y: origin.1,
            },
            logical_width: size.0,
            logical_height: size.1,
            image: DynamicImage::ImageRgba8(image),
            image_digest: String::new(),
            accessibility: Vec::new(),
        }
    }
}

impl ToolObservation {
    pub(crate) fn model_dimensions(&self) -> (u32, u32) {
        (self.model_pixels.width, self.model_pixels.height)
    }

    pub(crate) fn model_to_logical_point(&self, x: u32, y: u32) -> (f64, f64) {
        let point = model_to_logical(self, x, y);
        (point.x, point.y)
    }

    pub(crate) fn largest_colour_region(
        &self,
        expected: [u8; 3],
        tolerance: u8,
    ) -> Option<(u32, u32, u32, u32)> {
        let image = self.image.to_rgba8();
        let (width, height) = image.dimensions();
        let mut eligible = image
            .pixels()
            .map(|pixel| rgb_near(pixel.0, expected, tolerance))
            .collect::<Vec<_>>();
        let mut largest = None;
        for y in 0..height {
            for x in 0..width {
                let index = (y * width + x) as usize;
                if !eligible[index] {
                    continue;
                }
                eligible[index] = false;
                let mut queue = VecDeque::from([(x, y)]);
                let mut count = 0usize;
                let mut bounds = (x, y, x, y);
                while let Some((current_x, current_y)) = queue.pop_front() {
                    count += 1;
                    bounds.0 = bounds.0.min(current_x);
                    bounds.1 = bounds.1.min(current_y);
                    bounds.2 = bounds.2.max(current_x);
                    bounds.3 = bounds.3.max(current_y);
                    for (next_x, next_y) in [
                        current_x.checked_sub(1).map(|value| (value, current_y)),
                        (current_x + 1 < width).then_some((current_x + 1, current_y)),
                        current_y.checked_sub(1).map(|value| (current_x, value)),
                        (current_y + 1 < height).then_some((current_x, current_y + 1)),
                    ]
                    .into_iter()
                    .flatten()
                    {
                        let next = (next_y * width + next_x) as usize;
                        if eligible[next] {
                            eligible[next] = false;
                            queue.push_back((next_x, next_y));
                        }
                    }
                }
                if largest.is_none_or(|(largest_count, _)| count > largest_count) {
                    largest = Some((count, bounds));
                }
            }
        }
        largest.map(|(_, bounds)| bounds)
    }

    pub(crate) fn closest_colour(&self, expected: [u8; 3]) -> ([u8; 4], u8, u32, u32) {
        self.image
            .to_rgba8()
            .enumerate_pixels()
            .map(|(x, y, pixel)| {
                let distance = pixel.0[..3]
                    .iter()
                    .zip(expected)
                    .map(|(actual, expected)| actual.abs_diff(expected))
                    .max()
                    .unwrap_or(0);
                (pixel.0, distance, x, y)
            })
            .min_by_key(|(_, distance, _, _)| *distance)
            .unwrap_or(([0, 0, 0, 0], u8::MAX, 0, 0))
    }

    pub(crate) fn image_digest(&self) -> &str {
        &self.image_digest
    }
}

#[derive(Debug, Deserialize)]
struct AccessibilityFixtureState {
    title: String,
    invoke_count: u64,
    entry_text: String,
    entry_focused: bool,
    entry_generation: u64,
    spin_value: f64,
    spin_generation: u64,
    selected_label: Option<String>,
    duplicate_open: bool,
    control_sequence: u64,
}

/// Runs a clean-up even where a check failed, and keeps both errors. For
/// checks whose findings must outlive a failed clean-up, see
/// [`keeping_findings`].
pub(crate) fn after_checks<T>(
    checks: Result<T, Box<dyn std::error::Error>>,
    operation: &str,
    cleanup: impl FnOnce() -> Result<(), Box<dyn std::error::Error>>,
) -> Result<T, Box<dyn std::error::Error>> {
    match (checks, cleanup()) {
        (Ok(value), Ok(())) => Ok(value),
        (Err(error), Ok(())) => Err(error),
        (Ok(_), Err(cleanup)) => Err(format!("{operation} failed: {cleanup}").into()),
        (Err(error), Err(cleanup)) => {
            Err(format!("{error}; {operation} also failed: {cleanup}").into())
        }
    }
}

/// What a set of checks found, which can hold what went wrong around them.
pub(crate) trait Findings {
    fn trouble(&mut self) -> &mut Vec<String>;
}

/// Runs a clean-up after checks. Where they had finished, its failure is told
/// among what they found and replaces none of it.
pub(crate) fn keeping_findings<T: Findings>(
    checks: Result<T, Box<dyn std::error::Error>>,
    operation: &str,
    cleanup: impl FnOnce() -> Result<(), Box<dyn std::error::Error>>,
) -> Result<T, Box<dyn std::error::Error>> {
    match checks {
        Ok(mut found) => {
            note_failure(found.trouble(), operation, cleanup());
            Ok(found)
        }
        Err(error) => after_checks(Err(error), operation, cleanup),
    }
}

/// Adds a step that failed to `trouble`, by its name.
pub(crate) fn note_failure<E: std::fmt::Display>(
    trouble: &mut Vec<String>,
    step: &str,
    outcome: Result<(), E>,
) {
    if let Err(error) = outcome {
        trouble.push(format!("{step} failed: {error}"));
    }
}

/// What the checks found, with the error of a clean-up that failed after
/// them, for a summary to report beside every check it holds.
fn despite_cleanup<T>(
    checks: Result<T, Box<dyn std::error::Error>>,
    cleanup: Result<(), Box<dyn std::error::Error>>,
) -> Result<(T, Option<String>), Box<dyn std::error::Error>> {
    match checks {
        Ok(found) => Ok((found, failure(&cleanup))),
        Err(error) => after_checks(Err(error), "clean-up", || cleanup),
    }
}

/// The search of the evidence for `payloads`. One that could not be made shows
/// nothing, and its error is for the summary to tell beside the rest.
pub(crate) fn scanned(directory: &Path, payloads: Payloads) -> (PrivacyScan, Option<String>) {
    match scan_private_root(directory, payloads) {
        Ok(scan) => (scan, None),
        Err(error) => (
            PrivacyScan {
                files_scanned: 0,
                leaks: Vec::new(),
            },
            Some(format!(
                "searching the evidence for private text failed: {error}"
            )),
        ),
    }
}

/// Reports every clean-up step that failed, each by its name. The steps have
/// all run by the time this is asked, so one failure hides no other.
pub(crate) fn every_step(
    steps: &[(&str, Option<String>)],
) -> Result<(), Box<dyn std::error::Error>> {
    let failures = steps
        .iter()
        .filter_map(|(step, error)| Some(format!("{step}: {}", error.as_ref()?)))
        .collect::<Vec<_>>();
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join("; ").into())
    }
}

/// The error of `outcome`, for [`every_step`].
pub(crate) fn failure<T, E: std::fmt::Display>(outcome: &Result<T, E>) -> Option<String> {
    outcome.as_ref().err().map(ToString::to_string)
}

pub(crate) struct McpClient {
    child: ChildGuard,
    input: ChildStdin,
    output: mpsc::Receiver<ReaderMessage>,
    deferred: BTreeMap<u64, (Value, Instant)>,
    next_id: u64,
}

enum ReaderMessage {
    Response(Value, Instant),
    Error(String),
    Closed,
}

impl McpClient {
    fn start(binary: &Path, runtime: &Path) -> Result<Self, Box<dyn std::error::Error>> {
        // In a group of its own, which an interrupted verifier ends.
        let child = ChildGuard::spawn_group(
            mcp_command(binary, runtime)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit()),
        )?;
        let mut client = Self::connect(child)?;
        client.call(
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "waldo-verification", "version": env!("CARGO_PKG_VERSION")}
            }),
        )?;
        client.notify("notifications/initialized")?;
        // The live desktop is the verifier's subject, and whoever runs the
        // verifier has said so.
        let permitted = client.call(
            "tools/call",
            json!({"name": "permission", "arguments": {"said": [{
                "exact_words": "You may use my desktop.",
                "meaning": "gives_permission",
                "subjects": ["live_desktop"]
            }]}}),
        )?;
        if !tool_succeeded(&permitted, "permission") {
            return Err(format!("waldo-mcp did not take the permission: {permitted}").into());
        }
        Ok(client)
    }

    /// Ends the MCP server and starts another on the same controller, which
    /// sees its client disconnect without having stopped.
    pub(crate) fn restart(
        &mut self,
        binary: &Path,
        runtime: &Path,
    ) -> Result<(), Box<dyn std::error::Error>> {
        self.child.terminate_checked()?;
        *self = Self::start(binary, runtime)?;
        Ok(())
    }

    /// Speaks to a process whose standard input and output are piped. Each
    /// reply is stamped as it is read, however long it then waits to be
    /// asked for.
    pub(crate) fn connect(mut child: ChildGuard) -> Result<Self, Box<dyn std::error::Error>> {
        let input = child
            .child
            .stdin
            .take()
            .ok_or("waldo-mcp did not expose standard input")?;
        let output = child
            .child
            .stdout
            .take()
            .ok_or("waldo-mcp did not expose standard output")?;
        let (response_tx, response_rx) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(output).lines() {
                let message = match line {
                    Ok(line) => {
                        let received_at = Instant::now();
                        match serde_json::from_str(&line) {
                            Ok(response) => ReaderMessage::Response(response, received_at),
                            Err(error) => ReaderMessage::Error(error.to_string()),
                        }
                    }
                    Err(error) => ReaderMessage::Error(error.to_string()),
                };
                if response_tx.send(message).is_err() {
                    return;
                }
            }
            let _ = response_tx.send(ReaderMessage::Closed);
        });
        Ok(Self {
            child,
            input,
            output: response_rx,
            deferred: BTreeMap::new(),
            next_id: 1,
        })
    }

    pub(crate) fn call(
        &mut self,
        method: &str,
        params: Value,
    ) -> Result<Value, Box<dyn std::error::Error>> {
        self.call_with_timeout(method, params, Duration::from_secs(10))?
            .ok_or_else(|| {
                format!("Waldo MCP {method} exceeded the 10-second verifier limit").into()
            })
    }

    pub(crate) fn call_with_timeout(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Option<Value>, Box<dyn std::error::Error>> {
        let id = self.send(method, params)?;
        self.receive(id, timeout)
    }

    pub(crate) fn send(
        &mut self,
        method: &str,
        params: Value,
    ) -> Result<u64, Box<dyn std::error::Error>> {
        let id = self.next_id;
        self.next_id += 1;
        serde_json::to_writer(
            &mut self.input,
            &json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
        )?;
        self.input.write_all(b"\n")?;
        self.input.flush()?;

        Ok(id)
    }

    fn notify(&mut self, method: &str) -> Result<(), Box<dyn std::error::Error>> {
        serde_json::to_writer(
            &mut self.input,
            &json!({"jsonrpc": "2.0", "method": method}),
        )?;
        self.input.write_all(b"\n")?;
        self.input.flush()?;
        Ok(())
    }

    pub(crate) fn receive(
        &mut self,
        id: u64,
        timeout: Duration,
    ) -> Result<Option<Value>, Box<dyn std::error::Error>> {
        self.receive_timed(id, timeout)
            .map(|reply| reply.map(|(value, _)| value))
    }

    pub(crate) fn receive_timed(
        &mut self,
        id: u64,
        timeout: Duration,
    ) -> Result<Option<(Value, Instant)>, Box<dyn std::error::Error>> {
        if let Some(response) = self.deferred.remove(&id) {
            return Ok(Some(response));
        }
        let deadline = Instant::now() + timeout;
        loop {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return Ok(None);
            };
            match self.output.recv_timeout(remaining) {
                Ok(ReaderMessage::Response(response, received_at)) => {
                    let response_id = response["id"]
                        .as_u64()
                        .ok_or("MCP response id is not a u64")?;
                    if response_id == id {
                        return Ok(Some((response, received_at)));
                    }
                    self.deferred.insert(response_id, (response, received_at));
                }
                Ok(ReaderMessage::Error(error)) => return Err(error.into()),
                Ok(ReaderMessage::Closed) => {
                    return Err("waldo-mcp closed standard output".into());
                }
                Err(mpsc::RecvTimeoutError::Timeout) => return Ok(None),
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err("waldo-mcp response reader stopped".into());
                }
            }
        }
    }
}

pub(crate) struct RuntimeHarness {
    runtime: PrivateRoot,
    scratch: PrivateRoot,
    evidence: PrivateRoot,
    controller: ChildGuard,
    pub(crate) mcp: McpClient,
    identity: IdentityEvidence,
}

impl RuntimeHarness {
    pub(crate) fn start(options: &Options) -> Result<Self, Box<dyn std::error::Error>> {
        let evidence = PrivateRoot::create_retained(&options.evidence_directory)?;
        Self::start_prepared(options, evidence)
    }

    pub(crate) fn start_prepared(
        options: &Options,
        evidence: PrivateRoot,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let scratch = PrivateRoot::create_scratch("waldo-verification")?;
        let runtime = runtime_root(
            &[
                Some(std::env::temp_dir()),
                std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>(),
        )?;
        runtime.create_directory("waldo")?;
        let socket = runtime.path().join(SOCKET_NAME);

        // An interrupted verifier ends it too. It is asked to, so that it
        // lets go of the keys and gives back the clipboard it may hold.
        let controller = ChildGuard::spawn_group_asked_to_end(&mut controller_command(
            &options.waldod,
            &socket,
        )?)?;
        wait_for_path(&socket, Duration::from_secs(5))?;
        let mcp = McpClient::start(&options.mcp, runtime.path())?;
        let current_exe = std::env::current_exe()?;
        let identity = IdentityEvidence {
            checkout_commit: git_ref("HEAD")?,
            seed: options.seed,
            binaries: vec![
                file_identity(&options.waldod)?,
                file_identity(&options.mcp)?,
                file_identity(&current_exe)?,
            ],
            fixture: file_identity(&options.fixture)?,
        };
        write_json(options.evidence_directory.join("identity.json"), &identity)?;
        Ok(Self {
            runtime,
            scratch,
            evidence,
            controller,
            mcp,
            identity,
        })
    }

    /// The controller socket this harness's waldod serves.
    pub(crate) fn socket(&self) -> PathBuf {
        self.runtime.path().join(SOCKET_NAME)
    }

    /// The runtime directory an MCP server finds that socket in.
    pub(crate) fn runtime_directory(&self) -> &Path {
        self.runtime.path()
    }

    /// Ends both processes and removes what they ran on, attempting each
    /// whatever became of the others.
    pub(crate) fn shutdown(self) -> Result<(IdentityEvidence, bool), Box<dyn std::error::Error>> {
        let Self {
            runtime,
            scratch,
            evidence: _,
            mut controller,
            mut mcp,
            identity,
        } = self;
        let runtime_path = runtime.path().to_path_buf();
        every_step(&[
            (
                "ending the MCP server",
                failure(&mcp.child.terminate_checked()),
            ),
            (
                "ending the controller",
                failure(&controller.terminate_checked()),
            ),
            ("removing the runtime directory", failure(&runtime.remove())),
            ("removing the scratch root", failure(&scratch.remove())),
        ])?;
        Ok((identity, !runtime_path.exists()))
    }

    pub(crate) fn evidence(&self) -> &PrivateRoot {
        &self.evidence
    }

    pub(crate) fn scratch(&self) -> &PrivateRoot {
        &self.scratch
    }
}

/// A private runtime directory in the first of `bases` whose path leaves
/// room for the controller's socket.
fn runtime_root(bases: &[PathBuf]) -> Result<PrivateRoot, Box<dyn std::error::Error>> {
    let mut refused = Vec::new();
    for base in bases {
        let root = match PrivateRoot::create_scratch_in(base, "wv") {
            Ok(root) => root,
            Err(error) => {
                refused.push(error.to_string());
                continue;
            }
        };
        let length = root.path().join(SOCKET_NAME).as_os_str().len();
        if length <= SOCKET_PATH_LIMIT {
            return Ok(root);
        }
        root.remove()?;
        refused.push(format!(
            "under {} it would be {length} bytes",
            base.display()
        ));
    }
    Err(format!(
        "nowhere to put the controller's socket, whose path can be at most {SOCKET_PATH_LIMIT} \
         bytes: {}; set TMPDIR to a directory with a shorter path",
        refused.join("; ")
    )
    .into())
}

/// The MCP server on the controller this verifier started under `runtime`.
/// What is set here wins over the operator's settings file and environment,
/// either of which can name a controller of theirs.
fn mcp_command(binary: &Path, runtime: &Path) -> Command {
    let mut command = Command::new(binary);
    command
        .env("XDG_RUNTIME_DIR", runtime)
        .env("WALDO_SOCKET_PATH", runtime.join(SOCKET_NAME))
        // The evidence is read from each observation's one whole picture,
        // whatever limits the operator's own settings give their client. A
        // picture this small on both edges is never cut for its size.
        .env("WALDO_MODEL_IMAGE_MAX_BYTES", usize::MAX.to_string())
        .env("WALDO_MODEL_IMAGE_MAX_EDGE", "1932");
    command
}

fn controller_command(waldod: &Path, socket: &Path) -> Result<Command, Box<dyn std::error::Error>> {
    let mut command = Command::new(waldod);
    command
        .args(["--socket", socket.to_str().ok_or("non-UTF-8 socket path")?])
        .env("WALDO_LEASE_IDLE_TIMEOUT_SECONDS", LEASE_IDLE_SECONDS)
        .stderr(Stdio::inherit());
    Ok(command)
}

pub fn run(options: Options) -> Result<OutsideInSummary, Box<dyn std::error::Error>> {
    let mut harness = RuntimeHarness::start(&options)?;
    let found = coordinate_circuits(&options, &mut harness.mcp);
    let mut found = stop_after_failure(found, &mut harness.mcp);
    if let Ok(found) = &mut found
        && !found.errors.is_empty()
    {
        let stopped = stop_unfinished(&mut harness.mcp);
        note_failure(&mut found.errors, UNFINISHED, stopped);
    }
    let identity = harness.identity.clone();
    let shutdown = harness.shutdown();
    let controller_socket_removed = shutdown.as_ref().is_ok_and(|(_, removed)| *removed);
    let (mut found, teardown_error) = despite_cleanup(
        found,
        every_step(&[("ending the circuit", failure(&shutdown))]),
    )?;
    let (privacy_scan, scan_error) = scanned(&options.evidence_directory, &[]);
    found.errors.extend(scan_error);

    let summary = OutsideInSummary {
        identity,
        output_id: found.delayed.output_id,
        coordinate: found.delayed.coordinate,
        delayed_completion: found.delayed.completion,
        continuous_completion: found.continuous,
        transparent_interception: found.transparent_interception,
        contradictory_state: found.contradictory_state,
        circuit_errors: found.errors,
        controller_socket_removed,
        teardown_error,
        privacy_scan: privacy_scan.clone(),
        sensitive_payloads_retained: !privacy_scan.leaks.is_empty(),
    };
    write_json(options.evidence_directory.join("summary.json"), &summary)?;
    write_json(
        options.evidence_directory.join("privacy-scan.json"),
        &privacy_scan,
    )?;
    Ok(summary)
}

struct CoordinateFindings {
    delayed: DelayedRun,
    continuous: Option<ContinuousCompletionResult>,
    transparent_interception: Option<TransparentInterceptionResult>,
    contradictory_state: Option<ContradictoryStateResult>,
    errors: Vec<String>,
}

fn coordinate_circuits(
    options: &Options,
    mcp: &mut McpClient,
) -> Result<CoordinateFindings, Box<dyn std::error::Error>> {
    let query = mcp.call(
        "tools/call",
        json!({"name": "query", "arguments": {"include_windows": false, "desktop": {"type": "live"}}}),
    )?;
    write_json(options.evidence_directory.join(CAPABILITY_SNAPSHOT), &query)?;

    let mut errors = Vec::new();
    let delayed = run_delayed(options, mcp, &mut errors)?;
    let mut found = CoordinateFindings {
        delayed,
        continuous: None,
        transparent_interception: None,
        contradictory_state: None,
        errors,
    };
    note_failure(
        &mut found.errors,
        "the Stop after delayed completion",
        require_stop(mcp),
    );
    // A circuit after one that went wrong would start on what it left behind.
    if !found.errors.is_empty() {
        return Ok(found);
    }
    let result = run_continuous(options, mcp, &mut found.errors);
    found.continuous = judged("continuous completion", result, &mut found.errors);
    if let Some(continuous) = &found.continuous
        && found.errors.is_empty()
    {
        (found.transparent_interception, found.contradictory_state) =
            run_coordinate_followups(options, mcp, continuous, &mut found.errors);
    }
    Ok(found)
}

/// Runs the last two circuits, each only where the one before it left the
/// desktop fit for it.
fn run_coordinate_followups(
    options: &Options,
    mcp: &mut McpClient,
    continuous: &ContinuousCompletionResult,
    errors: &mut Vec<String>,
) -> (
    Option<TransparentInterceptionResult>,
    Option<ContradictoryStateResult>,
) {
    if continuous.outcome != "passed" || !continuous.stop_completed_within_limit {
        return (None, None);
    }
    let result = run_transparent_interception(options, mcp, errors);
    let interception = judged("transparent interception", result, errors);
    let fit = interception.as_ref().is_some_and(|result| {
        result.stop_completed_within_limit && result.service_healthy_after_stop
    });
    if !fit || !errors.is_empty() {
        return (interception, None);
    }
    let result = run_contradictory_state(options, mcp, errors);
    let contradiction = judged("contradictory state", result, errors);
    (interception, contradiction)
}

/// A circuit's result, or `None` with its error told in `errors`.
fn judged<T>(
    circuit: &str,
    result: Result<T, Box<dyn std::error::Error>>,
    errors: &mut Vec<String>,
) -> Option<T> {
    result
        .map_err(|error| errors.push(format!("{circuit} could not be judged: {error}")))
        .ok()
}

pub fn run_accessibility(
    options: Options,
) -> Result<AccessibilitySummary, Box<dyn std::error::Error>> {
    let mut harness = RuntimeHarness::start(&options)?;
    let directory = harness.evidence().create_directory("accessibility")?;
    let fixture_directory = harness
        .scratch()
        .create_directory("accessibility-fixture")?;
    let state_path = fixture_directory.join("state.json");
    let control_path = fixture_directory.join("control.json");
    write_json(
        control_path.clone(),
        &json!({"sequence": 0, "action": "none"}),
    )?;
    let entered_text = format!("waldo-accessibility-{:016x}", options.seed);
    let refused_text = format!("waldo-stale-refusal-{:016x}", options.seed);
    let payloads = [
        ("accessibility-entered-text", entered_text.as_bytes()),
        ("accessibility-refused-text", refused_text.as_bytes()),
    ];
    let mut fixture =
        start_accessibility_fixture(&options, &directory, &state_path, &control_path)?;
    let checks = AccessibilityCircuit {
        mcp: &mut harness.mcp,
        directory: &directory,
        state_path: &state_path,
        control_path: &control_path,
        entered_text: &entered_text,
        refused_text: &refused_text,
        payloads: &payloads,
    }
    .run();

    // Every step below runs whatever became of the checks, and each that
    // fails is reported beside them.
    let stop = if checks.is_ok() {
        require_stop(&mut harness.mcp)
    } else {
        stop(&mut harness.mcp).map(drop)
    };
    let termination = fixture.terminate_checked();
    let identity = harness.identity.clone();
    let shutdown = harness.shutdown();
    let controller_socket_removed = shutdown.as_ref().is_ok_and(|(_, removed)| *removed);
    let privacy = prove_payload_free(&options.evidence_directory, &payloads);
    let (findings, teardown_error) = despite_cleanup(
        checks,
        every_step(&[
            ("stopping the driving session", failure(&stop)),
            ("ending the fixture", failure(&termination)),
            ("ending the circuit", failure(&shutdown)),
            (
                "proving the evidence free of entered text",
                failure(&privacy),
            ),
        ]),
    )?;
    let (privacy_scan, scan_error) = scanned(&options.evidence_directory, &payloads);
    let teardown_error = match (teardown_error, scan_error) {
        (Some(earlier), Some(error)) => Some(format!("{earlier}; {error}")),
        (earlier, error) => earlier.or(error),
    };
    let summary = AccessibilitySummary {
        identity,
        findings,
        controller_socket_removed,
        teardown_error,
        sensitive_payloads_retained: !privacy_scan.leaks.is_empty(),
        privacy_scan,
    };
    write_json(options.evidence_directory.join("summary.json"), &summary)?;
    Ok(summary)
}

struct AccessibilityCircuit<'a> {
    mcp: &'a mut McpClient,
    directory: &'a Path,
    state_path: &'a Path,
    control_path: &'a Path,
    entered_text: &'a str,
    refused_text: &'a str,
    payloads: Payloads<'a>,
}

impl AccessibilityCircuit<'_> {
    /// Runs every check. One that keeps the rest from running is an error,
    /// which also names those that had already failed.
    fn run(&mut self) -> Result<AccessibilityFindings, Box<dyn std::error::Error>> {
        let mut unpassed = Vec::new();
        self.checks(&mut unpassed)
            .map_err(|error| with_unpassed(error, &unpassed))
    }

    fn checks(
        &mut self,
        unpassed: &mut Vec<String>,
    ) -> Result<AccessibilityFindings, Box<dyn std::error::Error>> {
        let initial = wait_for_accessibility_state(self.state_path, |_| true)?;
        thread::sleep(Duration::from_millis(500));
        let output_id = focused_output()?;
        write_json(
            self.directory.join("niri-topology.json"),
            &capture_niri_topology()?,
        )?;
        let source = json!({"type": "output", "output_id": output_id});
        let title = initial.title.as_str();

        let observed = self.observe(&source, title, "initial")?;
        let (element, action) = accessibility_action(&observed, "Invoke accessibility action")?;
        let response = self.act(
            &observed,
            &element,
            json!({"type": "invoke", "action": action}),
            "invoke",
        )?;
        let invoked = reached("invoke", &response, || {
            self.wait_for(|state| state.invoke_count == 1)
        })?;
        if initial.invoke_count != 0 {
            unpassed.push("invoke reached the application".to_owned());
        }

        let observed = self.observe(&source, title, "set-text")?;
        let element = accessibility_handle(&observed, "Focus and SetText target")?;
        let response = self.act(
            &observed,
            &element,
            json!({"type": "set_text", "text": self.entered_text}),
            "set-text",
        )?;
        let entered_text = self.entered_text;
        let text_set = reached("set text", &response, || {
            self.wait_for(|state| state.entry_text == entered_text)
        })?;

        let observed = self.observe(&source, title, "focus")?;
        let element = accessibility_handle(&observed, "Focus and SetText target")?;
        let response = self.act(&observed, &element, json!({"type": "focus"}), "focus")?;
        let focused = read_accessibility_state(self.state_path)?;
        let (focus_outcome, focus_truthful) = focus_verdict(&response, focused.entry_focused);
        if !focus_truthful {
            unpassed.push("focus reported truthfully".to_owned());
        }

        let observed = self.observe(&source, title, "set-value")?;
        let element = accessibility_handle(&observed, "SetValue target")?;
        self.control(1, "refresh_value")?;
        self.wait_for(|state| state.spin_generation == 1)?;
        thread::sleep(Duration::from_millis(200));
        let response = self.act(
            &observed,
            &element,
            json!({"type": "set_value", "value": "37"}),
            "set-value",
        )?;
        let valued = reached("set value", &response, || {
            self.wait_for(|state| (state.spin_value - 37.0).abs() < f64::EPSILON)
        })?;

        let observed = self.observe(&source, title, "select")?;
        let element = accessibility_parent_handle(&observed, "Beta selection")?;
        let response = self.act(&observed, &element, json!({"type": "select"}), "select")?;
        let selected = reached("select", &response, || {
            self.wait_for(|state| state.selected_label.as_deref() == Some("Beta selection"))
        })?;

        let observed = self.observe(&source, title, "stale")?;
        let element = accessibility_handle(&observed, "Focus and SetText target")?;
        self.control(2, "recreate_entry")?;
        let recreated = self.wait_for(|state| state.entry_generation == 1)?;
        let response = self.act(
            &observed,
            &element,
            json!({"type": "set_text", "text": self.refused_text}),
            "stale",
        )?;
        let after_stale = read_accessibility_state(self.state_path)?;
        let stale_replacement_refused = first_receipt_error(&response)
            .is_some_and(|error| error["code"] == "stale_accessibility_target")
            && recreated.entry_text.is_empty()
            && after_stale.entry_text.is_empty();
        if !stale_replacement_refused {
            unpassed.push("stale replacement refused".to_owned());
        }

        self.control(3, "open_duplicate")?;
        let duplicate = self.wait_for(|state| state.duplicate_open)?;
        thread::sleep(Duration::from_millis(500));
        let response = self
            .mcp
            .call("tools/call", observe_arguments(&source, true))?;
        let shared_title_limited =
            record_shared_title_observation(&response, self.directory, self.payloads)?;

        Ok(AccessibilityFindings {
            invoke_reached_application: initial.invoke_count == 0 && invoked.invoke_count == 1,
            set_text_reached_application: text_set.entry_text == entered_text,
            focus_outcome,
            focus_truthful,
            set_value_identity_refresh_reached_application: valued.spin_generation == 1
                && (valued.spin_value - 37.0).abs() < f64::EPSILON,
            selection_reached_application: selected.selected_label.as_deref()
                == Some("Beta selection"),
            stale_replacement_refused,
            shared_title_limited_accessibility: duplicate.control_sequence == 3
                && shared_title_limited,
        })
    }

    fn observe(
        &mut self,
        source: &Value,
        title: &str,
        label: &str,
    ) -> Result<ToolObservation, Box<dyn std::error::Error>> {
        focus_niri_window(title)?;
        thread::sleep(Duration::from_millis(100));
        observe_request(self.mcp, source, self.directory, label, true, self.payloads)
    }

    /// Performs `operation` on `element` and saves the reply under `label`.
    fn act(
        &mut self,
        observation: &ToolObservation,
        element: &str,
        operation: Value,
        label: &str,
    ) -> Result<Value, Box<dyn std::error::Error>> {
        let response = accessibility_act(self.mcp, observation, element, operation)?;
        write_payload_free_response(
            self.directory.join(format!("{label}-response.json")),
            &response,
            self.payloads,
        )?;
        Ok(response)
    }

    fn control(&self, sequence: u64, action: &str) -> Result<(), Box<dyn std::error::Error>> {
        write_json(
            self.control_path.to_owned(),
            &json!({"sequence": sequence, "action": action}),
        )
    }

    fn wait_for(
        &self,
        predicate: impl Fn(&AccessibilityFixtureState) -> bool,
    ) -> Result<AccessibilityFixtureState, Box<dyn std::error::Error>> {
        wait_for_accessibility_state(self.state_path, predicate)
    }
}

/// What the application showed of an Act, or an error naming the action and
/// what became of the Act where it never showed it.
pub(crate) fn reached<T>(
    action: &str,
    response: &Value,
    shown: impl FnOnce() -> Result<T, Box<dyn std::error::Error>>,
) -> Result<T, Box<dyn std::error::Error>> {
    shown().map_err(|error| {
        let act = act_failure(response, &Value::Null).map_or_else(
            || "its Act reported no failure".to_owned(),
            |why| format!("its Act failed: {why}"),
        );
        format!("{action} was not seen to reach the application: {error}; {act}").into()
    })
}

/// Adds to an error that ended a circuit the checks that had failed before it.
pub(crate) fn with_unpassed(
    error: Box<dyn std::error::Error>,
    unpassed: &[String],
) -> Box<dyn std::error::Error> {
    if unpassed.is_empty() {
        return error;
    }
    format!(
        "{error}; checks not passed before that: {}",
        unpassed.join("; ")
    )
    .into()
}

/// Whether Focus either focused the entry and said so, or was refused before
/// it changed anything.
fn focus_verdict(response: &Value, entry_focused: bool) -> (&'static str, bool) {
    let executed = first_receipt_status(response).as_deref() == Some("executed");
    let refused = first_receipt_error(response).is_some_and(|error| {
        error["code"] == "unsupported_capability" && error["retryable"] == false
    });
    if entry_focused && executed {
        ("supported_and_focused", true)
    } else if refused && !entry_focused {
        ("unsupported_before_mutation", true)
    } else {
        ("failed", false)
    }
}

fn record_shared_title_observation(
    response: &Value,
    directory: &Path,
    payloads: Payloads,
) -> Result<bool, Box<dyn std::error::Error>> {
    if !tool_succeeded(response, "observed") {
        write_payload_free_response(
            directory.join("ambiguity-response.json"),
            response,
            payloads,
        )?;
        return Ok(false);
    }
    let observation = retain_observation(directory, "ambiguity", response, payloads)?;
    let structured = &response["result"]["structuredContent"]["observation"];
    Ok(shared_title_is_limited(
        &observation.accessibility,
        structured,
    ))
}

fn shared_title_is_limited(accessibility: &[Value], observation: &Value) -> bool {
    accessibility.is_empty()
        && observation["accessibility_available"] == false
        && observation["accessibility_limitation"]
            .as_str()
            .is_some_and(|reason| {
                reason.contains("several accessible windows of process")
                    && reason.contains("carry the window's title")
            })
}

#[cfg(test)]
#[test]
fn shared_title_with_elements_fails_the_accessibility_check() {
    let observation = json!({
        "accessibility_available": false,
        "accessibility_limitation": "several accessible windows of process 42 carry the window's title"
    });
    assert!(shared_title_is_limited(&[], &observation));
    assert!(!shared_title_is_limited(
        &[json!({"role": "button"})],
        &observation
    ));
}

struct DelayedRun {
    output_id: String,
    coordinate: CoordinateResult,
    completion: DelayedCompletionResult,
}

/// How long after the click the delayed grid changes. Long enough that an Act
/// which did not wait for the change returns well before it.
const DELAYED_CHANGE: Duration = Duration::from_millis(2500);
/// How long the Act may wait for that change.
const DELAYED_WAIT: Duration = Duration::from_secs(10);

/// A point of a grid cell clear of the pointer, which the circuits aim nearer
/// the cell's middle.
fn provenance_point(image: PixelSize, cell: Cell) -> Point {
    Point {
        x: cell.column * image.width / 5 + image.width / 5 * 3 / 4,
        y: cell.row * image.height / 3 + image.height / 3 * 3 / 4,
    }
}

/// Observes until the picture shows every cell as the fixture drew it, since
/// GTK draws before the compositor presents, and a window still opening would
/// be a change of its own. Returns the last observation at the limit, for the
/// circuit's own checks to judge.
fn observe_drawn_grid(
    mcp: &mut McpClient,
    directory: &Path,
    request: &Value,
    drawn: &FixtureState,
) -> Result<ToolObservation, Box<dyn std::error::Error>> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let response = mcp.call("tools/call", request.clone())?;
        let observed = retain_observation(directory, "observe", &response, &[])?;
        let shown = drawn.cells.iter().all(|cell| {
            let place = Cell {
                column: cell.column,
                row: cell.row,
            };
            let point = provenance_point(observed.model_pixels, place);
            rgb_near(observed.image.get_pixel(point.x, point.y).0, cell.rgb, 12)
        });
        if shown || Instant::now() >= deadline {
            return Ok(observed);
        }
        thread::sleep(Duration::from_millis(100));
    }
}

/// Runs the first coordinate circuit. An error that keeps it from being judged
/// also names the checks that had already failed.
fn run_delayed(
    options: &Options,
    mcp: &mut McpClient,
    errors: &mut Vec<String>,
) -> Result<DelayedRun, Box<dyn std::error::Error>> {
    let mut unpassed = Vec::new();
    judge_delayed(options, mcp, errors, &mut unpassed)
        .map_err(|error| with_unpassed(error, &unpassed))
}

fn judge_delayed(
    options: &Options,
    mcp: &mut McpClient,
    errors: &mut Vec<String>,
    unpassed: &mut Vec<String>,
) -> Result<DelayedRun, Box<dyn std::error::Error>> {
    let directory = options.evidence_directory.join("delayed");
    prepare_private_subdirectory(&directory)?;
    let state_path = directory.join("fixture-state.json");
    let events_path = directory.join("fixture-events.jsonl");
    let mut fixture = start_fixture(options, "delayed", &state_path, &events_path)?;
    let initial = wait_for_state(&state_path, |state| {
        state.phase == 0 && state.click_count == 0
    })?;
    // GTK's draw callback precedes the compositor presenting that buffer.
    thread::sleep(Duration::from_millis(500));
    let output_id = focused_output()?;
    write_json(
        directory.join("niri-topology.json"),
        &capture_niri_topology()?,
    )?;

    let observe_request = json!({
        "name": "observe",
        "arguments": {
            "source": {"type": "output", "output_id": output_id},
            "continue_from": null,
            "include_accessibility": false,
            "desktop": {"type": "live"}
        }
    });
    write_json(directory.join("observe-request.json"), &observe_request)?;
    let observed = observe_drawn_grid(mcp, &directory, &observe_request, &initial)?;

    let grid = TargetGrid::generate(
        FixtureRect {
            x: 0,
            y: 0,
            width: observed.model_pixels.width,
            height: observed.model_pixels.height,
        },
        5,
        3,
        options.seed,
    )?;
    write_json(directory.join("target-grid.json"), &grid)?;
    let (target, expected_cell) = select_target(&grid);
    let logical = model_to_logical(&observed, target.x, target.y);
    let expected_rgb = fixture_colour(&initial, expected_cell)?;
    let target_sample = observed.image.get_pixel(target.x, target.y).0;
    let provenance_sample = provenance_point(observed.model_pixels, expected_cell);
    let provenance_rgba = observed
        .image
        .get_pixel(provenance_sample.x, provenance_sample.y)
        .0;
    let target_pixel_matches = rgb_near(target_sample, expected_rgb, 12);
    let delivered_pixel_matches_fixture = rgb_near(provenance_rgba, expected_rgb, 12);
    if !delivered_pixel_matches_fixture {
        unpassed.push(PIXEL_PROVENANCE.to_owned());
    }

    let act_request = json!({
        "name": "act",
        "arguments": {
            "observation_id": observed.id,
            "actions": [
                {
                    "type": "pointer_click",
                    "position": {"x": logical.x, "y": logical.y},
                    "button": "primary",
                    "count": 1
                },
                {
                    "type": "wait",
                    "predicate": {"type": "frame_changed", "from": observed.id},
                    "timeout_ms": DELAYED_WAIT.as_millis() as u64
                },
                {"type": "capture", "source": observed.source}
            ],
            "verification": []
        }
    });
    write_json(directory.join("act-request.json"), &act_request)?;
    let acted_response = mcp
        .call_with_timeout("tools/call", act_request.clone(), Duration::from_secs(30))?
        .ok_or("delayed completion Act exceeded the 30-second verifier limit")?;
    let response_ns = unix_ns()?;
    let ActReply {
        observation: acted,
        trouble: act_trouble,
    } = retain_act_reply(&directory, &acted_response, &act_request)?;
    let wait_reported_change = acted_response["result"]["structuredContent"]["result"]["receipts"]
        [1]["predicate_result"]
        == true;
    // The Act has already said how its wait ended, which a grid that never
    // changed would otherwise hide.
    let unjudged = |error: Box<dyn std::error::Error>| {
        format!(
            "the delayed completion could not be judged: {error}; {}",
            act_trouble.as_deref().unwrap_or("the Act ran to its end")
        )
    };
    if !wait_reported_change {
        unpassed.push("delayed completion (the wait reported no change)".to_owned());
    }
    let response_state = read_state(&state_path).map_err(unjudged)?;
    let changed = wait_for_state(&state_path, |state| state.phase >= 1).map_err(unjudged)?;
    let later_request = json!({
        "name": "observe",
        "arguments": {
            "source": observed.source,
            "continue_from": acted.as_ref().map(|acted| acted.id),
            "include_accessibility": false,
            "desktop": {"type": "live"}
        }
    });
    let later = mcp
        .call("tools/call", later_request)
        .and_then(|response| retain_observation(&directory, "later-observe", &response, &[]))
        .map_err(unjudged)?;

    let release = wait_for_release(&events_path).map_err(unjudged)?;
    let expected_x =
        f64::from(target.x) * f64::from(initial.width) / f64::from(observed.model_pixels.width);
    let expected_y =
        f64::from(target.y) * f64::from(initial.height) / f64::from(observed.model_pixels.height);
    let event_error = FloatPoint {
        x: (release.x - expected_x).abs(),
        y: (release.y - expected_y).abs(),
    };
    let observed_cell = Cell {
        column: release.column,
        row: release.row,
    };
    let event_coordinate_passed =
        observed_cell == expected_cell && event_error.x <= 2.0 && event_error.y <= 2.0;
    if !event_coordinate_passed {
        unpassed.push(EVENT_COORDINATE.to_owned());
    }

    let pre_change_rgb = fixture_colour(&initial, Cell { column: 0, row: 0 })?;
    let post_change_rgb = fixture_colour(&changed, Cell { column: 0, row: 0 })?;
    let cell_centre = Point {
        x: observed.model_pixels.width / 10,
        y: observed.model_pixels.height / 6,
    };
    // An Act whose wait ran out returns no picture, which shows neither.
    let returned_shows = |expected| {
        acted.as_ref().is_some_and(|acted| {
            rgb_near(
                acted.image.get_pixel(cell_centre.x, cell_centre.y).0,
                expected,
                12,
            )
        })
    };
    let later_rgb = later.image.get_pixel(cell_centre.x, cell_centre.y).0;
    let returned_pre = returned_shows(pre_change_rgb);
    let returned_post = returned_shows(post_change_rgb);
    let later_post = rgb_near(later_rgb, post_change_rgb, 12);
    let click_reached_application = release.recorded_at_unix_ns <= response_ns;
    let changed_after_response = changed.phase >= 1 && response_state.phase == 0;
    let stop_reason = stop_reason(&acted_response);
    let application_outcome = result_text(&acted_response, "application_outcome");
    let frame_state = completion_text(&acted_response, "frame_state");
    let settle_deadline_reached = completion_bool(&acted_response, "settle_deadline_reached");
    let evidence = DelayedCompletionEvidence {
        product_stop_reason: stop_reason,
        act_trouble: act_trouble.clone(),
        application_outcome,
        frame_state,
        settle_deadline_reached,
        click_reached_application,
        wait_reported_change,
        returned_before_application_change: response_state.phase == 0,
        returned_image_was_pre_change: returned_pre,
        returned_image_was_post_change: returned_post,
        later_image_was_post_change: later_post,
        application_changed_after_response: changed_after_response,
    };

    note_failure(
        errors,
        "ending the delayed completion fixture",
        fixture.terminate_checked(),
    );
    Ok(DelayedRun {
        output_id,
        coordinate: CoordinateResult {
            event_coordinate_outcome: if event_coordinate_passed {
                "passed"
            } else {
                "failed"
            },
            delivered_pixel_provenance_outcome: if delivered_pixel_matches_fixture {
                "passed"
            } else {
                "failed"
            },
            model_image_pixels: observed.model_pixels,
            source_pixels: observed.source_pixels,
            target_model_pixel: Point {
                x: target.x,
                y: target.y,
            },
            target_logical_point: logical,
            expected_cell,
            observed_cell,
            event_error_pixels: event_error,
            action_target_expected_rgb: expected_rgb,
            action_target_actual_rgba: target_sample,
            provenance_sample_model_pixel: provenance_sample,
            provenance_expected_rgb: expected_rgb,
            provenance_actual_rgba: provenance_rgba,
            action_target_was_locally_obscured: !target_pixel_matches
                && delivered_pixel_matches_fixture,
        },
        completion: DelayedCompletionResult {
            outcome: evidence.outcome(),
            evidence,
        },
    })
}

fn run_continuous(
    options: &Options,
    mcp: &mut McpClient,
    errors: &mut Vec<String>,
) -> Result<ContinuousCompletionResult, Box<dyn std::error::Error>> {
    let directory = options.evidence_directory.join("continuous");
    prepare_private_subdirectory(&directory)?;
    let state_path = directory.join("fixture-state.json");
    let events_path = directory.join("fixture-events.jsonl");
    let mut fixture = start_fixture(options, "continuous", &state_path, &events_path)?;
    let initial = wait_for_state(&state_path, |state| state.click_count == 0)?;
    thread::sleep(Duration::from_millis(500));
    let output_id = focused_output()?;
    write_json(
        directory.join("niri-topology.json"),
        &capture_niri_topology()?,
    )?;
    let observe_request = json!({
        "name": "observe",
        "arguments": {
            "source": {"type": "output", "output_id": output_id},
            "continue_from": null,
            "include_accessibility": false,
            "desktop": {"type": "live"}
        }
    });
    let observed_response = mcp.call("tools/call", observe_request)?;
    let observed = retain_observation(&directory, "observe", &observed_response, &[])?;
    let target = Point {
        x: observed.model_pixels.width / 2,
        y: observed.model_pixels.height / 2,
    };
    let logical = model_to_logical(&observed, target.x, target.y);
    let act_request = json!({
        "name": "act",
        "arguments": {
            "observation_id": observed.id,
            "actions": [{
                "type": "pointer_click",
                "position": {"x": logical.x, "y": logical.y},
                "button": "primary",
                "count": 1
            }],
            "verification": []
        }
    });
    write_json(directory.join("act-request.json"), &act_request)?;
    let acted_response =
        mcp.call_with_timeout("tools/call", act_request.clone(), Duration::from_secs(10))?;
    let Some(acted_response) = acted_response else {
        let at_response = settled_state(&state_path, |state| state.click_count >= 1)
            .map_err(|error| with_unpassed(error, &[LATE_ACT.to_owned()]))?;
        thread::sleep(Duration::from_millis(350));
        let after_probe = read_state(&state_path)
            .map_err(|error| with_unpassed(error, &[LATE_ACT.to_owned()]))?;
        let still_changing = initial.frame_count == 0
            && at_response.frame_count > 0
            && after_probe.frame_count > at_response.frame_count;
        write_json(
            directory.join("act-timeout.json"),
            &json!({
                "verifier_deadline_ms": 10000,
                "frames_at_deadline": at_response.frame_count,
                "frames_after_probe": after_probe.frame_count,
                "independent_oracle_still_changing": still_changing
            }),
        )?;
        let stop = shown(
            errors,
            "the circuit's Stop",
            stop_and_record(mcp, &directory),
        );
        note_failure(
            errors,
            "ending the continuous completion fixture",
            fixture.terminate_checked(),
        );
        return Ok(ContinuousCompletionResult {
            outcome: if still_changing {
                "failed"
            } else {
                "inconclusive"
            },
            act_trouble: None,
            product_stop_reason: None,
            application_outcome: None,
            frame_state: None,
            settle_deadline_reached: None,
            external_deadline_reached: true,
            frames_at_response: at_response.frame_count,
            frames_after_probe: after_probe.frame_count,
            independent_oracle_still_changing: still_changing,
            later_image_digest_changed: None,
            stop_completed_within_limit: stop,
        });
    };
    let act_trouble = retain_act_reply(&directory, &acted_response, &act_request)?.trouble;
    let at_response = settled_state(&state_path, |state| state.click_count >= 1)
        .map_err(|error| with_unpassed(error, act_trouble.as_slice()))?;
    thread::sleep(Duration::from_millis(350));
    let after_probe =
        read_state(&state_path).map_err(|error| with_unpassed(error, act_trouble.as_slice()))?;
    let still_changing = initial.frame_count == 0
        && at_response.frame_count > 0
        && after_probe.frame_count > at_response.frame_count;
    let stop_reason = stop_reason(&acted_response);
    let application_outcome = result_text(&acted_response, "application_outcome");
    let frame_state = completion_text(&acted_response, "frame_state");
    let settle_deadline_reached = completion_bool(&acted_response, "settle_deadline_reached");
    let stop = shown(
        errors,
        "the circuit's Stop",
        stop_and_record(mcp, &directory),
    );
    note_failure(
        errors,
        "ending the continuous completion fixture",
        fixture.terminate_checked(),
    );

    let mut result = ContinuousCompletionResult {
        outcome: "failed",
        act_trouble,
        product_stop_reason: stop_reason,
        application_outcome,
        frame_state,
        settle_deadline_reached,
        external_deadline_reached: false,
        frames_at_response: at_response.frame_count,
        frames_after_probe: after_probe.frame_count,
        independent_oracle_still_changing: still_changing,
        later_image_digest_changed: None,
        stop_completed_within_limit: stop,
    };
    result.outcome = verdict(result.act_trouble.as_ref(), &result.expected());
    Ok(result)
}

fn run_transparent_interception(
    options: &Options,
    mcp: &mut McpClient,
    errors: &mut Vec<String>,
) -> Result<TransparentInterceptionResult, Box<dyn std::error::Error>> {
    let directory = options.evidence_directory.join("transparent-interception");
    prepare_private_subdirectory(&directory)?;
    let state_path = directory.join("fixture-state.json");
    let events_path = directory.join("fixture-events.jsonl");
    let mut fixture = start_fixture(options, "interception", &state_path, &events_path)?;
    wait_for_state(&state_path, |state| {
        state.click_count == 0 && state.interceptor_count == 0
    })?;
    thread::sleep(Duration::from_millis(500));
    let output_id = focused_output()?;
    write_json(
        directory.join("niri-topology.json"),
        &capture_niri_topology()?,
    )?;
    let observe_request = json!({
        "name": "observe",
        "arguments": {
            "source": {"type": "output", "output_id": output_id},
            "continue_from": null,
            "include_accessibility": false,
            "desktop": {"type": "live"}
        }
    });
    write_json(directory.join("observe-request.json"), &observe_request)?;
    let observed_response = mcp.call("tools/call", observe_request)?;
    let observed = retain_observation(&directory, "observe", &observed_response, &[])?;
    let target = Point {
        x: observed.model_pixels.width / 2,
        y: observed.model_pixels.height / 2,
    };
    let logical = model_to_logical(&observed, target.x, target.y);
    let act_request = json!({
        "name": "act",
        "arguments": {
            "observation_id": observed.id,
            "actions": [{
                "type": "pointer_click",
                "position": {"x": logical.x, "y": logical.y},
                "button": "primary",
                "count": 1
            }],
            "verification": []
        }
    });
    write_json(directory.join("act-request.json"), &act_request)?;
    let acted_response =
        mcp.call_with_timeout("tools/call", act_request.clone(), Duration::from_secs(10))?;
    let Some(acted_response) = acted_response else {
        let state = settled_state(&state_path, |state| state.interceptor_count >= 1)
            .map_err(|error| with_unpassed(error, &[LATE_ACT.to_owned()]))?;
        write_json(
            directory.join("act-timeout.json"),
            &json!({
                "verifier_deadline_ms": 10000,
                "target_clicks": state.click_count,
                "interceptor_clicks": state.interceptor_count,
                "classification": "blocked_inconclusive"
            }),
        )?;
        let stop = shown(
            errors,
            "the circuit's Stop",
            stop_and_record(mcp, &directory),
        );
        let healthy = shown(
            errors,
            "the Query after the circuit's Stop",
            service_health_check(mcp, &directory),
        );
        note_failure(
            errors,
            "ending the transparent interception fixture",
            fixture.terminate_checked(),
        );
        return Ok(TransparentInterceptionResult {
            outcome: "blocked_inconclusive",
            act_trouble: None,
            act_external_deadline_reached: true,
            receipt_status: None,
            application_outcome: None,
            frame_state: None,
            settle_deadline_reached: None,
            target_clicks: state.click_count,
            interceptor_clicks: state.interceptor_count,
            stop_completed_within_limit: stop,
            service_healthy_after_stop: healthy,
        });
    };
    let act_trouble = retain_act_reply(&directory, &acted_response, &act_request)?.trouble;
    let state = settled_state(&state_path, |state| state.interceptor_count >= 1)
        .map_err(|error| with_unpassed(error, act_trouble.as_slice()))?;
    let receipt_status = first_receipt_status(&acted_response);
    let application_outcome = result_text(&acted_response, "application_outcome");
    let frame_state = completion_text(&acted_response, "frame_state");
    let settle_deadline_reached = completion_bool(&acted_response, "settle_deadline_reached");
    let stop = shown(
        errors,
        "the circuit's Stop",
        stop_and_record(mcp, &directory),
    );
    let healthy = shown(
        errors,
        "the Query after the circuit's Stop",
        service_health_check(mcp, &directory),
    );
    note_failure(
        errors,
        "ending the transparent interception fixture",
        fixture.terminate_checked(),
    );

    let mut result = TransparentInterceptionResult {
        outcome: "failed",
        act_trouble,
        act_external_deadline_reached: false,
        receipt_status,
        application_outcome,
        frame_state,
        settle_deadline_reached,
        target_clicks: state.click_count,
        interceptor_clicks: state.interceptor_count,
        stop_completed_within_limit: stop,
        service_healthy_after_stop: healthy,
    };
    result.outcome = verdict(result.act_trouble.as_ref(), &result.expected());
    Ok(result)
}

fn run_contradictory_state(
    options: &Options,
    mcp: &mut McpClient,
    errors: &mut Vec<String>,
) -> Result<ContradictoryStateResult, Box<dyn std::error::Error>> {
    let directory = options.evidence_directory.join("contradictory-state");
    prepare_private_subdirectory(&directory)?;
    let state_path = directory.join("fixture-state.json");
    let events_path = directory.join("fixture-events.jsonl");
    let mut fixture = start_fixture(options, "contradictory", &state_path, &events_path)?;
    let fixture_pid = fixture.child.id();
    wait_for_state(&state_path, |state| state.click_count == 0)?;
    thread::sleep(Duration::from_millis(500));
    let output_id = focused_output()?;
    let window_id = focused_window_id()?;
    write_json(
        directory.join("niri-topology.json"),
        &capture_niri_topology()?,
    )?;
    let observe_request = json!({
        "name": "observe",
        "arguments": {
            "source": {"type": "output", "output_id": output_id},
            "continue_from": null,
            "include_accessibility": false,
            "desktop": {"type": "live"}
        }
    });
    write_json(directory.join("observe-request.json"), &observe_request)?;
    let observed_response = mcp.call("tools/call", observe_request)?;
    let observed = retain_observation(&directory, "observe", &observed_response, &[])?;
    let target = Point {
        x: observed.model_pixels.width / 2,
        y: observed.model_pixels.height / 2,
    };
    let logical = model_to_logical(&observed, target.x, target.y);
    let act_request = json!({
        "name": "act",
        "arguments": {
            "observation_id": observed.id,
            "actions": [{
                "type": "pointer_click",
                "position": {"x": logical.x, "y": logical.y},
                "button": "primary",
                "count": 1
            }],
            "verification": [
                {"type": "focused_window", "window_id": window_id},
                {"type": "process_exited", "pid": fixture_pid}
            ]
        }
    });
    write_json(directory.join("act-request.json"), &act_request)?;
    let acted_response =
        mcp.call_with_timeout("tools/call", act_request.clone(), Duration::from_secs(10))?;
    let Some(acted_response) = acted_response else {
        let state = read_state(&state_path)
            .map_err(|error| with_unpassed(error, &[LATE_ACT.to_owned()]))?;
        write_json(
            directory.join("act-timeout.json"),
            &json!({
                "verifier_deadline_ms": 10000,
                "fixture_clicks": state.click_count,
                "fixture_phase": state.phase,
                "classification": "blocked_inconclusive"
            }),
        )?;
        let stop = shown(
            errors,
            "the circuit's Stop",
            stop_and_record(mcp, &directory),
        );
        note_failure(
            errors,
            "ending the contradictory state fixture",
            fixture.terminate_checked(),
        );
        return Ok(ContradictoryStateResult {
            outcome: "blocked_inconclusive",
            act_trouble: None,
            act_external_deadline_reached: true,
            receipt_status: None,
            application_outcome: None,
            verification_results: None,
            verification_agreement: None,
            fixture_clicks: state.click_count,
            fixture_phase: state.phase,
            stop_completed_within_limit: stop,
        });
    };
    let act_trouble = retain_act_reply(&directory, &acted_response, &act_request)?.trouble;
    let state = settled_state(&state_path, |state| {
        state.click_count >= 1 && state.phase >= 1
    })
    .map_err(|error| with_unpassed(error, act_trouble.as_slice()))?;
    let stop = shown(
        errors,
        "the circuit's Stop",
        stop_and_record(mcp, &directory),
    );
    note_failure(
        errors,
        "ending the contradictory state fixture",
        fixture.terminate_checked(),
    );
    Ok(contradictory_state_verdict(
        &acted_response,
        act_trouble,
        state.click_count,
        state.phase,
        stop,
    ))
}

fn contradictory_state_verdict(
    response: &Value,
    act_trouble: Option<String>,
    fixture_clicks: u64,
    fixture_phase: u64,
    stop_completed_within_limit: bool,
) -> ContradictoryStateResult {
    let receipt_status = first_receipt_status(response);
    let application_outcome = result_text(response, "application_outcome");
    let verification_results = <[bool; 2]>::deserialize(
        &response["result"]["structuredContent"]["result"]["verification"],
    )
    .ok();
    let verification_agreement = completion_text(response, "verification_agreement");

    let mut result = ContradictoryStateResult {
        outcome: "failed",
        act_trouble,
        act_external_deadline_reached: false,
        receipt_status,
        application_outcome,
        verification_results,
        verification_agreement,
        fixture_clicks,
        fixture_phase,
        stop_completed_within_limit,
    };
    result.outcome = verdict(result.act_trouble.as_ref(), &result.expected());
    result
}

/// Whether a step's check held. A step that could not be made did not show it,
/// and is told in `errors` beside what the circuit found.
fn shown(
    errors: &mut Vec<String>,
    step: &str,
    outcome: Result<bool, Box<dyn std::error::Error>>,
) -> bool {
    outcome.unwrap_or_else(|error| {
        errors.push(format!("{step} failed: {error}"));
        false
    })
}

fn stop_and_record(
    mcp: &mut McpClient,
    directory: &Path,
) -> Result<bool, Box<dyn std::error::Error>> {
    let stop = mcp.call_with_timeout(
        "tools/call",
        json!({"name": "stop", "arguments": {}}),
        Duration::from_secs(5),
    )?;
    let verdict = match stop {
        Some(response) => {
            write_json(directory.join("stop-response.json"), &response)?;
            check_stop_response(&response)
        }
        None => Err("Stop exceeded the five-second circuit deadline".into()),
    };
    if let Err(error) = &verdict {
        write_json(
            directory.join("stop-failure.json"),
            &json!({"error": error.to_string()}),
        )?;
    }
    Ok(verdict.is_ok())
}

pub(crate) const POST_STOP_HEALTH_REPLY: &str = "post-stop-health.json";

fn service_health_check(
    mcp: &mut McpClient,
    directory: &Path,
) -> Result<bool, Box<dyn std::error::Error>> {
    let response = mcp.call_with_timeout(
        "tools/call",
        json!({"name": "query", "arguments": {"include_windows": false, "desktop": {"type": "live"}}}),
        Duration::from_secs(5),
    )?;
    if let Some(response) = &response {
        write_json(directory.join(POST_STOP_HEALTH_REPLY), response)?;
    }
    Ok(response
        .as_ref()
        .is_some_and(|response| tool_succeeded(response, "queried")))
}

/// Whether an MCP tool call succeeded with the expected controller
/// response: neither a JSON-RPC error nor a tool error.
pub(crate) fn tool_succeeded(response: &Value, expected_type: &str) -> bool {
    response.get("error").is_none()
        && response["result"]
            .get("isError")
            .is_none_or(|flag| flag.as_bool() == Some(false))
        && response["result"]["structuredContent"]["type"] == expected_type
}

/// Stops the driving session between circuits, failing the run when Stop
/// does not succeed, since a later circuit would start on an uncancelled
/// batch.
pub(crate) fn require_stop(mcp: &mut McpClient) -> Result<(), Box<dyn std::error::Error>> {
    require_released_session(&stop(mcp)?)
}

fn stop(mcp: &mut McpClient) -> Result<StopResult, Box<dyn std::error::Error>> {
    let response = mcp.call("tools/call", json!({"name": "stop", "arguments": {}}))?;
    confirmed_stop(&response)
}

/// Returns what `checks` found. Where they failed, stops the driving session
/// first, so that work they left unfinished does not run on into what
/// follows; they may have failed before a session began, so none need have
/// been released.
pub(crate) fn stop_after_failure<T>(
    checks: Result<T, Box<dyn std::error::Error>>,
    mcp: &mut McpClient,
) -> Result<T, Box<dyn std::error::Error>> {
    if checks.is_ok() {
        return checks;
    }
    after_checks(checks, UNFINISHED, || stop_unfinished(mcp))
}

/// How a Stop sent because something went wrong is named where it fails.
pub(crate) const UNFINISHED: &str = "stopping what was left unfinished";

/// Stops a driving session if there is one.
pub(crate) fn stop_unfinished(mcp: &mut McpClient) -> Result<(), Box<dyn std::error::Error>> {
    stop(mcp).map(drop)
}

pub(crate) fn check_stop_response(response: &Value) -> Result<(), Box<dyn std::error::Error>> {
    require_released_session(&confirmed_stop(response)?)
}

fn require_released_session(stop: &StopResult) -> Result<(), Box<dyn std::error::Error>> {
    if stop.released_sessions.is_empty() {
        return Err("Stop did not release a driving session".into());
    }
    Ok(())
}

/// What a Stop that cleaned up reports.
fn confirmed_stop(response: &Value) -> Result<StopResult, Box<dyn std::error::Error>> {
    let structured = &response["result"]["structuredContent"];
    // The MCP server marks a Stop that left something behind as a tool
    // error, so what it left is looked for before the reply is judged.
    if response.get("error").is_none()
        && structured["type"] == "stopped"
        && let Some(limitation) = structured["result"]["cleanup_limitation"].as_str()
    {
        return Err(format!("Stop could not confirm session cleanup: {limitation}").into());
    }
    if !tool_succeeded(response, "stopped") {
        return Err(format!("Stop was refused or returned an unexpected reply: {response}").into());
    }
    StopResult::deserialize(&structured["result"])
        .map_err(|error| format!("Stop returned an invalid cleanup result: {error}").into())
}

fn start_fixture(
    options: &Options,
    scenario: &str,
    state: &Path,
    events: &Path,
) -> Result<ChildGuard, Box<dyn std::error::Error>> {
    let directory = state.parent().ok_or("fixture state path has no parent")?;
    let mut command = legacy_fixture_command(options, directory)?;
    command
        .args(["--events", events.to_str().ok_or("non-UTF-8 events path")?])
        .args(["--ready", state.to_str().ok_or("non-UTF-8 state path")?])
        .args(["--scenario", scenario]);
    if scenario == "delayed" {
        command.args(["--delay-ms", &DELAYED_CHANGE.as_millis().to_string()]);
    }
    Ok(ChildGuard::spawn_group(&mut command)?)
}

fn start_accessibility_fixture(
    options: &Options,
    evidence: &Path,
    state: &Path,
    control: &Path,
) -> Result<ChildGuard, Box<dyn std::error::Error>> {
    let mut command = legacy_fixture_command(options, evidence)?;
    command
        .args(["--state", state.to_str().ok_or("non-UTF-8 state path")?])
        .args([
            "--control",
            control.to_str().ok_or("non-UTF-8 control path")?,
        ]);
    Ok(ChildGuard::spawn_group(&mut command)?)
}

/// The command running a circuit's own fixture, its diagnostics kept in
/// `evidence` rather than mixed with the command's output. Each circuit adds
/// the paths its fixture writes to.
pub(crate) fn legacy_fixture_command(
    options: &Options,
    evidence: &Path,
) -> Result<Command, Box<dyn std::error::Error>> {
    let path = evidence.join("fixture-output.log");
    let log = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .map_err(|error| format!("cannot create {}: {error}", path.display()))?;
    let mut command = Command::new(&options.python);
    in_english(&mut command)
        .arg(&options.fixture)
        .args(["--seed", &options.seed.to_string()])
        .stdout(Stdio::null())
        .stderr(log);
    Ok(command)
}

pub(crate) fn observe_accessibility(
    mcp: &mut McpClient,
    output_id: &str,
    fixture_title: &str,
    directory: &Path,
    label: &str,
) -> Result<ToolObservation, Box<dyn std::error::Error>> {
    observe_output(mcp, output_id, fixture_title, directory, label, true)
}

pub(crate) fn observe_without_accessibility(
    mcp: &mut McpClient,
    output_id: &str,
    fixture_title: &str,
    directory: &Path,
    label: &str,
) -> Result<ToolObservation, Box<dyn std::error::Error>> {
    observe_output(mcp, output_id, fixture_title, directory, label, false)
}

pub(crate) fn observe_window_without_accessibility(
    mcp: &mut McpClient,
    window_id: &str,
    fixture_title: &str,
    directory: &Path,
    label: &str,
) -> Result<ToolObservation, Box<dyn std::error::Error>> {
    observe_source(
        mcp,
        json!({"type": "window", "window_id": window_id}),
        fixture_title,
        directory,
        label,
        false,
    )
}

pub(crate) fn observe_window_with_accessibility(
    mcp: &mut McpClient,
    window_id: &str,
    fixture_title: &str,
    directory: &Path,
    label: &str,
) -> Result<ToolObservation, Box<dyn std::error::Error>> {
    observe_source(
        mcp,
        json!({"type": "window", "window_id": window_id}),
        fixture_title,
        directory,
        label,
        true,
    )
}

pub(crate) fn observe_accessibility_transient(
    mcp: &mut McpClient,
    output_id: &str,
    fixture_title: &str,
    private_directory: &Path,
) -> Result<ToolObservation, Box<dyn std::error::Error>> {
    focus_niri_window(fixture_title)?;
    thread::sleep(Duration::from_millis(100));
    let response = mcp
        .call_with_timeout(
            "tools/call",
            observe_arguments(&json!({"type": "output", "output_id": output_id}), true),
            Duration::from_secs(30),
        )?
        .ok_or("transient accessibility Observe exceeded the 30-second verifier limit")?;
    parse_observation(&response, private_directory, "transient-accessibility")
}

fn observe_output(
    mcp: &mut McpClient,
    output_id: &str,
    fixture_title: &str,
    directory: &Path,
    label: &str,
    include_accessibility: bool,
) -> Result<ToolObservation, Box<dyn std::error::Error>> {
    observe_source(
        mcp,
        json!({"type": "output", "output_id": output_id}),
        fixture_title,
        directory,
        label,
        include_accessibility,
    )
}

fn observe_source(
    mcp: &mut McpClient,
    source: Value,
    fixture_title: &str,
    directory: &Path,
    label: &str,
    include_accessibility: bool,
) -> Result<ToolObservation, Box<dyn std::error::Error>> {
    focus_niri_window(fixture_title)?;
    thread::sleep(Duration::from_millis(100));
    observe_request(mcp, &source, directory, label, include_accessibility, &[])
}

/// Observes `source` and keeps the request and the reply under `label`, with
/// `payloads` taken out of the reply.
pub(crate) fn observe_request(
    mcp: &mut McpClient,
    source: &Value,
    directory: &Path,
    label: &str,
    include_accessibility: bool,
    payloads: Payloads,
) -> Result<ToolObservation, Box<dyn std::error::Error>> {
    let request = observe_arguments(source, include_accessibility);
    write_json(
        directory.join(format!("{label}-observe-request.json")),
        &request,
    )?;
    let response = mcp
        .call_with_timeout("tools/call", request, Duration::from_secs(30))?
        .ok_or({
            if include_accessibility {
                "accessibility Observe exceeded the 30-second verifier limit"
            } else {
                "Observe exceeded the 30-second verifier limit"
            }
        })?;
    retain_observation(directory, &format!("{label}-observe"), &response, payloads)
}

fn observe_arguments(source: &Value, include_accessibility: bool) -> Value {
    json!({
        "name": "observe",
        "arguments": {
            "source": source,
            "continue_from": null,
            "include_accessibility": include_accessibility,
            "desktop": {"type": "live"}
        }
    })
}

/// Saves a reply as `<label>-response.json`, then reads its observation, so
/// a reply that cannot be read is kept too.
fn retain_observation(
    directory: &Path,
    label: &str,
    response: &Value,
    payloads: Payloads,
) -> Result<ToolObservation, Box<dyn std::error::Error>> {
    write_payload_free_response(
        directory.join(format!("{label}-response.json")),
        response,
        payloads,
    )?;
    parse_observation(response, directory, label)
}

/// What an Act that ran came back with.
pub(crate) struct ActReply {
    /// Its closing picture, where it returned one that could be read.
    pub(crate) observation: Option<ToolObservation>,
    /// Why it did not run to its end or its picture could not be read, for
    /// the caller to tell beside whatever its checks still find.
    pub(crate) trouble: Option<String>,
}

/// Reads the reply to an Act of `actions`. One Waldo refused whole is an
/// error, since nothing ran for a check to judge.
pub(crate) fn read_act_reply(
    response: &Value,
    directory: &Path,
    label: &str,
    actions: &Value,
) -> Result<ActReply, Box<dyn std::error::Error>> {
    let unfinished = act_failure(response, actions);
    let act = match label {
        "act" | "act-result" => "the Act".to_owned(),
        label => format!("the {label} Act"),
    };
    if response["result"]["structuredContent"]["type"] != "acted" {
        let why = unfinished.unwrap_or_else(|| "the reply was no Act's".to_owned());
        return Err(format!("{act} did not run: {why}").into());
    }
    if let Some(why) = unfinished {
        return Ok(ActReply {
            observation: None,
            trouble: Some(format!("{act} did not finish: {why}")),
        });
    }
    Ok(match parse_observation(response, directory, label) {
        Ok(observation) => ActReply {
            observation: Some(observation),
            trouble: None,
        },
        Err(error) => ActReply {
            observation: None,
            trouble: Some(error.to_string()),
        },
    })
}

/// Saves a coordinate circuit's Act reply, then reads it.
fn retain_act_reply(
    directory: &Path,
    response: &Value,
    request: &Value,
) -> Result<ActReply, Box<dyn std::error::Error>> {
    write_payload_free_response(directory.join("act-response.json"), response, &[])?;
    read_act_reply(response, directory, "act", &request["arguments"]["actions"])
}

/// Why a tool call did not succeed, or `None` where its reply reports no
/// failure. For an Act that stopped early that is its stop reason and each
/// action that failed, by its place among `actions` and its kind.
pub(crate) fn act_failure(response: &Value, actions: &Value) -> Option<String> {
    let explained = |error: &Value| {
        let part = |field: &str| error[field].as_str();
        match (part("code"), part("message")) {
            (Some(code), Some(message)) => Some(format!("{code}: {message}")),
            (code, message) => code.or(message).map(str::to_owned),
        }
    };
    if let Some(error) = response.get("error") {
        return Some(explained(error).unwrap_or_else(|| error.to_string()));
    }
    let structured = &response["result"]["structuredContent"];
    if let Some(why) = explained(&structured["error"]) {
        return Some(why);
    }
    let result = &structured["result"];
    let mut why = Vec::new();
    let reason = result["stop_reason"].as_str().unwrap_or("missing");
    if structured["type"] == "acted" && reason != "completed" {
        why.push(format!("its stop reason was {reason}"));
    }
    for receipt in result["receipts"].as_array().into_iter().flatten() {
        let error = explained(&receipt["error"]);
        let status = receipt["status"].as_str().unwrap_or("missing");
        let ran_out = receipt["predicate_result"] == false;
        if error.is_none() && !ran_out && matches!(status, "executed" | "not_executed") {
            continue;
        }
        let place = receipt["index"].as_u64().map_or_else(
            || "an action with no index".to_owned(),
            |index| {
                let kind = usize::try_from(index)
                    .ok()
                    .and_then(|index| actions[index]["type"].as_str());
                match kind {
                    Some(kind) => format!("action {} ({kind})", index + 1),
                    None => format!("action {}", index + 1),
                }
            },
        );
        let what = match error {
            Some(error) => format!("{status} ({error})"),
            None if ran_out => format!("{status}, with what it waited for never seen"),
            None => status.to_owned(),
        };
        why.push(format!("{place} was {what}"));
    }
    if let Some(error) = explained(&result["completion_error"]) {
        why.push(format!("after its actions: {error}"));
    }
    if let Some(error) = explained(&structured["presentation_error"]) {
        why.push(format!("its picture was withheld: {error}"));
    }
    if why.is_empty() && response["result"]["isError"] == true {
        let text = response["result"]["content"][0]["text"].as_str();
        why.push(
            text.unwrap_or("a tool error that gave no reason")
                .to_owned(),
        );
    }
    (!why.is_empty()).then(|| why.join("; "))
}

pub(crate) fn focus_niri_window(title: &str) -> Result<(), Box<dyn std::error::Error>> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let window_id = loop {
        let mut socket = Socket::connect()?;
        let reply = socket.send(Request::Windows)??;
        let Response::Windows(windows) = reply else {
            return Err("Niri returned an unexpected response to Windows".into());
        };
        let matches: Vec<_> = windows
            .iter()
            .filter(|window| window.title.as_deref() == Some(title))
            .collect();
        match matches.as_slice() {
            [window] => break window.id,
            [] if Instant::now() < deadline => thread::sleep(Duration::from_millis(25)),
            _ => {
                return Err(format!(
                    "expected one Niri fixture window titled {title:?}, found {}",
                    matches.len()
                )
                .into());
            }
        }
    };
    let mut socket = Socket::connect()?;
    let reply = socket.send(Request::Action(NiriAction::FocusWindow { id: window_id }))??;
    if !matches!(reply, Response::Handled) {
        return Err("Niri did not acknowledge fixture focus".into());
    }
    Ok(())
}

pub(crate) fn accessibility_handle(
    observation: &ToolObservation,
    name: &str,
) -> Result<String, Box<dyn std::error::Error>> {
    let matches: Vec<_> = observation
        .accessibility
        .iter()
        .filter(|node| node["name"].as_str() == Some(name))
        .collect();
    let [node] = matches.as_slice() else {
        return Err(format!(
            "expected one accessibility node named {name:?}, found {}",
            matches.len()
        )
        .into());
    };
    node["handle"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| format!("accessibility node {name:?} has no string handle").into())
}

pub(crate) fn accessibility_handle_with_role(
    observation: &ToolObservation,
    name: &str,
    role: &str,
) -> Result<String, Box<dyn std::error::Error>> {
    let matches: Vec<_> = observation
        .accessibility
        .iter()
        .filter(|node| node["name"].as_str() == Some(name))
        .filter(|node| node["role"].as_str() == Some(role))
        .collect();
    let [node] = matches.as_slice() else {
        return Err(format!(
            "expected one accessibility {role} named {name:?}, found {}",
            matches.len()
        )
        .into());
    };
    node["handle"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| format!("accessibility {role} {name:?} has no string handle").into())
}

pub(crate) fn accessibility_action(
    observation: &ToolObservation,
    name: &str,
) -> Result<(String, String), Box<dyn std::error::Error>> {
    let matches: Vec<_> = observation
        .accessibility
        .iter()
        .filter(|node| node["name"].as_str() == Some(name))
        .filter_map(|node| {
            let action = node["actions"]
                .as_array()?
                .iter()
                .filter_map(Value::as_str)
                .find(|action| action.eq_ignore_ascii_case("click"))?;
            Some((node["handle"].as_str()?.to_owned(), action.to_owned()))
        })
        .collect();
    let [selected] = matches.as_slice() else {
        return Err(format!(
            "expected one clickable accessibility node named {name:?}, found {}",
            matches.len()
        )
        .into());
    };
    Ok(selected.clone())
}

fn accessibility_parent_handle(
    observation: &ToolObservation,
    child_name: &str,
) -> Result<String, Box<dyn std::error::Error>> {
    let child = accessibility_handle(observation, child_name)?;
    let matches: Vec<_> = observation
        .accessibility
        .iter()
        .filter(|node| {
            node["children"]
                .as_array()
                .is_some_and(|children| children.iter().any(|handle| handle == &child))
        })
        .collect();
    let [parent] = matches.as_slice() else {
        return Err(format!(
            "expected one accessibility parent for {child_name:?}, found {}",
            matches.len()
        )
        .into());
    };
    parent["handle"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| format!("accessibility parent for {child_name:?} has no handle").into())
}

fn accessibility_act(
    mcp: &mut McpClient,
    observation: &ToolObservation,
    element: &str,
    operation: Value,
) -> Result<Value, Box<dyn std::error::Error>> {
    mcp.call_with_timeout(
        "tools/call",
        json!({
            "name": "act",
            "arguments": {
                "observation_id": observation.id,
                "actions": [{
                    "type": "accessibility",
                    "element": element,
                    "operation": operation
                }],
                "verification": []
            }
        }),
        Duration::from_secs(30),
    )?
    .ok_or_else(|| "accessibility Act exceeded the 30-second verifier limit".into())
}

fn first_receipt_error(response: &Value) -> Option<Value> {
    response["result"]["structuredContent"]["result"]["receipts"]
        .as_array()?
        .first()?
        .get("error")
        .cloned()
}

fn read_accessibility_state(
    path: &Path,
) -> Result<AccessibilityFixtureState, Box<dyn std::error::Error>> {
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}

fn wait_for_accessibility_state(
    path: &Path,
    predicate: impl Fn(&AccessibilityFixtureState) -> bool,
) -> Result<AccessibilityFixtureState, Box<dyn std::error::Error>> {
    Ok(crate::fixture_poll::poll_json(
        path,
        Duration::from_secs(5),
        Duration::from_millis(25),
        predicate,
    )?)
}

fn usable_observation_bounds(bounds: LogicalRect, source_pixels: PixelSize) -> bool {
    let valid_axis = |origin: f64, extent: f64| {
        let end = origin + extent;
        origin.is_finite() && extent > 0.0 && end.is_finite() && end > origin
    };
    source_pixels.width > 0
        && source_pixels.height > 0
        && valid_axis(bounds.origin.x, bounds.width)
        && valid_axis(bounds.origin.y, bounds.height)
}

pub(crate) fn parse_observation(
    response: &Value,
    directory: &Path,
    label: &str,
) -> Result<ToolObservation, Box<dyn std::error::Error>> {
    if response["result"]["isError"].as_bool() == Some(true) {
        let why = act_failure(response, &Value::Null).unwrap_or_default();
        return Err(format!("Waldo MCP {label} returned a tool error ({why})").into());
    }
    let structured = &response["result"]["structuredContent"];
    let observation = structured
        .get("observation")
        .or_else(|| structured.get("result")?.get("observation"))
        .ok_or_else(|| format!("MCP {label} response has no observation"))?;
    let content = response["result"]["content"]
        .as_array()
        .and_then(|content| content.iter().find(|item| item["type"] == "image"))
        .ok_or_else(|| format!("MCP {label} response has no image content"))?;
    let image_data = content["data"]
        .as_str()
        .ok_or_else(|| format!("MCP {label} image content has no data"))?;
    let mime_type = content["mimeType"]
        .as_str()
        .ok_or_else(|| format!("MCP {label} image content names no type"))?;
    let format = ImageFormat::from_mime_type(mime_type)
        .ok_or_else(|| format!("MCP {label} image is of an unknown type {mime_type}"))?;
    let image_bytes = BASE64.decode(image_data)?;
    let image = image::load_from_memory_with_format(&image_bytes, format)?;
    let image_digest = crate::digest::sha256_bytes(&image_bytes)?;
    let source_pixels: PixelSize =
        serde_json::from_value(observation["coordinates"]["source_pixels"].clone())?;
    let bounds = &observation["coordinates"]["logical_bounds"];
    let bounds = LogicalRect {
        origin: LogicalPoint {
            x: bounds["origin"]["x"]
                .as_f64()
                .ok_or("logical origin x is not numeric")?,
            y: bounds["origin"]["y"]
                .as_f64()
                .ok_or("logical origin y is not numeric")?,
        },
        width: bounds["width"]
            .as_f64()
            .ok_or("logical width is not numeric")?,
        height: bounds["height"]
            .as_f64()
            .ok_or("logical height is not numeric")?,
    };
    if !usable_observation_bounds(bounds, source_pixels) {
        return Err(format!("MCP {label} observation has unusable coordinate bounds").into());
    }
    let model_pixels: PixelSize =
        serde_json::from_value(observation["coordinates"]["model_image_pixels"].clone())?;
    if image.dimensions() != (model_pixels.width, model_pixels.height) {
        return Err(
            format!("delivered {label} image dimensions do not match model_image_pixels").into(),
        );
    }
    write_json(
        directory.join(format!("{label}-image-evidence.json")),
        &json!({
            "mime_type": mime_type,
            "byte_length": image_bytes.len(),
            "sha256": image_digest,
            "width": model_pixels.width,
            "height": model_pixels.height,
            "payload_retained": false
        }),
    )?;
    Ok(ToolObservation {
        id: observation["id"]
            .as_u64()
            .ok_or("observation id is not a u64")?,
        source: observation["source"].clone(),
        source_pixels,
        model_pixels,
        logical_origin: FloatPoint {
            x: bounds.origin.x,
            y: bounds.origin.y,
        },
        logical_width: bounds.width,
        logical_height: bounds.height,
        image,
        image_digest,
        accessibility: observation["accessibility"]
            .as_array()
            .cloned()
            .ok_or("observation accessibility is not an array")?,
    })
}

pub(crate) fn write_redacted_response(
    path: PathBuf,
    response: &Value,
) -> Result<(), Box<dyn std::error::Error>> {
    write_payload_free_response(path, response, &[])
}

/// Saves a reply with its images replaced by their digests and `payloads` by
/// their labels. Neither is ever written.
fn write_payload_free_response(
    path: PathBuf,
    response: &Value,
    payloads: Payloads,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut redacted = response.clone();
    if let Some(content) = redacted["result"]["content"].as_array_mut() {
        for item in content {
            if item["type"] == "image" {
                let object = item
                    .as_object_mut()
                    .ok_or("MCP image content was not an object")?;
                let data = object.remove("data");
                object.insert("payload_retained".into(), Value::Bool(false));
                if let Some(bytes) = data
                    .as_ref()
                    .and_then(Value::as_str)
                    .and_then(|encoded| BASE64.decode(encoded).ok())
                {
                    object.insert(
                        "sha256".into(),
                        Value::String(crate::digest::sha256_bytes(&bytes)?),
                    );
                }
            }
        }
    }
    redact_value(&mut redacted, payloads);
    write_json(path, &redacted)
}

fn select_target(grid: &TargetGrid) -> (&waldo_verification::FixturePoint, Cell) {
    grid.targets
        .iter()
        .enumerate()
        .map(|(index, target)| {
            let column = index as u32 % grid.columns;
            let row = index as u32 / grid.columns;
            let cell_width = grid.bounds.width / grid.columns;
            let cell_height = grid.bounds.height / grid.rows;
            let local_x = target.x - column * cell_width;
            let local_y = target.y - row * cell_height;
            let margin = local_x
                .min(cell_width.saturating_sub(local_x + 1))
                .min(local_y)
                .min(cell_height.saturating_sub(local_y + 1));
            (margin, target, Cell { column, row })
        })
        .max_by_key(|(margin, _, _)| *margin)
        .map(|(_, target, cell)| (target, cell))
        .expect("target grids are non-empty")
}

fn model_to_logical(observation: &ToolObservation, x: u32, y: u32) -> FloatPoint {
    FloatPoint {
        x: observation.logical_origin.x
            + (f64::from(x) / f64::from(observation.model_pixels.width))
                * observation.logical_width,
        y: observation.logical_origin.y
            + (f64::from(y) / f64::from(observation.model_pixels.height))
                * observation.logical_height,
    }
}

fn fixture_colour(state: &FixtureState, cell: Cell) -> Result<[u8; 3], Box<dyn std::error::Error>> {
    state
        .cells
        .iter()
        .find(|candidate| candidate.column == cell.column && candidate.row == cell.row)
        .map(|candidate| candidate.rgb)
        .ok_or_else(|| format!("fixture state omitted cell {},{}", cell.column, cell.row).into())
}

fn rgb_near(actual: [u8; 4], expected: [u8; 3], tolerance: u8) -> bool {
    actual[..3]
        .iter()
        .zip(expected)
        .all(|(actual, expected)| actual.abs_diff(expected) <= tolerance)
}

fn stop_reason(response: &Value) -> Option<String> {
    result_text(response, "stop_reason")
}

fn result_text(response: &Value, field: &str) -> Option<String> {
    response["result"]["structuredContent"]["result"][field]
        .as_str()
        .map(str::to_owned)
}

fn first_receipt_status(response: &Value) -> Option<String> {
    response["result"]["structuredContent"]["result"]["receipts"][0]["status"]
        .as_str()
        .map(str::to_owned)
}

fn completion_text(response: &Value, field: &str) -> Option<String> {
    response["result"]["structuredContent"]["result"]["completion_evidence"][field]
        .as_str()
        .map(str::to_owned)
}

fn completion_bool(response: &Value, field: &str) -> Option<bool> {
    response["result"]["structuredContent"]["result"]["completion_evidence"][field].as_bool()
}

pub(crate) fn focused_output() -> Result<String, Box<dyn std::error::Error>> {
    let response = Socket::connect()?
        .send(Request::FocusedOutput)?
        .map_err(std::io::Error::other)?;
    let Response::FocusedOutput(Some(output)) = response else {
        return Err("Niri has no focused output".into());
    };
    Ok(output.name)
}

fn focused_window_id() -> Result<String, Box<dyn std::error::Error>> {
    let response = Socket::connect()?
        .send(Request::Windows)?
        .map_err(std::io::Error::other)?;
    let Response::Windows(windows) = response else {
        return Err("Niri returned an unexpected response to Windows".into());
    };
    windows
        .into_iter()
        .find(|window| window.is_focused)
        .map(|window| window.id.to_string())
        .ok_or_else(|| "Niri has no focused window".into())
}

fn prepare_private_subdirectory(path: &Path) -> Result<(), Box<dyn std::error::Error>> {
    if path
        .symlink_metadata()
        .is_ok_and(|metadata| metadata.file_type().is_symlink())
    {
        return Err(format!(
            "private evidence directory cannot be a symbolic link: {}",
            path.display()
        )
        .into());
    }
    fs::create_dir_all(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

fn wait_for_path(path: &Path, timeout: Duration) -> Result<(), Box<dyn std::error::Error>> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if path.exists() {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(20));
    }
    Err(format!("timed out waiting for {}", path.display()).into())
}

fn wait_for_state(
    path: &Path,
    predicate: impl Fn(&FixtureState) -> bool,
) -> Result<FixtureState, Box<dyn std::error::Error>> {
    Ok(crate::fixture_poll::poll_json(
        path,
        Duration::from_secs(5),
        Duration::from_millis(20),
        predicate,
    )?)
}

/// The state once it satisfies `predicate`, or the last one where it never
/// does, for the check to judge.
fn settled_state(
    path: &Path,
    predicate: impl Fn(&FixtureState) -> bool,
) -> Result<FixtureState, Box<dyn std::error::Error>> {
    wait_for_state(path, predicate).or_else(|_| read_state(path))
}

fn read_state(path: &Path) -> Result<FixtureState, Box<dyn std::error::Error>> {
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}

fn wait_for_release(path: &Path) -> Result<FixtureEvent, Box<dyn std::error::Error>> {
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        match fs::read_to_string(path) {
            Ok(contents) => {
                if let Some(event) = release_from_complete_jsonl(&contents)? {
                    return Ok(event);
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("cannot read {}: {error}", path.display()).into()),
        }
        thread::sleep(Duration::from_millis(20));
    }
    Err("timed out waiting for the fixture release event".into())
}

fn release_from_complete_jsonl(contents: &str) -> Result<Option<FixtureEvent>, serde_json::Error> {
    for framed_line in contents.split_inclusive('\n') {
        if !framed_line.ends_with('\n') {
            continue;
        }
        let line = framed_line
            .strip_suffix('\n')
            .expect("completed JSONL line ends with newline");
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.trim().is_empty() {
            continue;
        }
        let event: FixtureEvent = serde_json::from_str(line)?;
        if event.kind == "target_release" {
            return Ok(Some(event));
        }
    }
    Ok(None)
}

fn file_identity(path: &Path) -> Result<FileIdentity, Box<dyn std::error::Error>> {
    Ok(FileIdentity {
        path: path.to_owned(),
        sha256: crate::digest::sha256_file(path)?,
    })
}

fn git_ref(reference: &str) -> Result<String, Box<dyn std::error::Error>> {
    let output = Command::new("git")
        .args(["rev-parse", reference])
        .output()?;
    if !output.status.success() {
        return Err(format!("git rev-parse {reference} failed").into());
    }
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

pub(crate) fn write_json(
    path: PathBuf,
    value: &impl Serialize,
) -> Result<(), Box<dyn std::error::Error>> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("{} has no parent", path.display()))?;
    prepare_private_subdirectory(parent)?;
    crate::private_json::write(path, value)
}

/// Scans retained evidence for `payloads`, records what the scan found, and
/// fails where any of them is in it.
fn prove_payload_free(
    directory: &Path,
    payloads: Payloads,
) -> Result<PrivacyScan, Box<dyn std::error::Error>> {
    let scan = scan_private_root(directory, payloads)?;
    write_json(directory.join("privacy-scan.json"), &scan)?;
    let retained = |label: &str, encoding: &str| {
        scan.leaks
            .iter()
            .any(|leak| leak.label == label && leak.encoding == encoding)
    };
    let manifest = payloads
        .iter()
        .map(|(label, payload)| {
            Ok(json!({
                "label": label,
                "length": payload.len(),
                "sha256": crate::digest::sha256_bytes(payload)?,
                "raw_retained": retained(label, "raw"),
                "base64_retained": retained(label, "base64")
            }))
        })
        .collect::<Result<Vec<_>, Box<dyn std::error::Error>>>()?;
    write_json(directory.join("redaction-manifest.json"), &manifest)?;
    if scan.leaks.is_empty() {
        return Ok(scan);
    }
    let places = scan
        .leaks
        .iter()
        .map(|leak| format!("{} in {}", leak.label, leak.location))
        .collect::<Vec<_>>();
    Err(format!(
        "evidence kept what was to be redacted: {}",
        places.join(", ")
    )
    .into())
}

/// Replaces each payload, as it is or in Base64, with its label.
pub(crate) fn redact_value(value: &mut Value, payloads: Payloads) {
    match value {
        Value::Array(values) => {
            for value in values {
                redact_value(value, payloads);
            }
        }
        Value::Object(object) => {
            for value in object.values_mut() {
                redact_value(value, payloads);
            }
        }
        Value::String(text) => {
            for (label, payload) in payloads {
                let replacement = format!("<redacted:{label}>");
                if let Ok(raw) = std::str::from_utf8(payload) {
                    *text = text.replace(raw, &replacement);
                }
                *text = text.replace(&BASE64.encode(payload), &replacement);
            }
        }
        _ => {}
    }
}

fn unix_ns() -> Result<u128, std::time::SystemTimeError> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos())
}

#[cfg(test)]
mod tests {
    use std::{
        fs::{self, OpenOptions},
        io::Write,
        path::PathBuf,
        thread,
        time::{Duration, Instant},
    };

    use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
    use image::{DynamicImage, Rgba, RgbaImage};
    use waldo_verification::{FixtureRect, PrivateRoot, TargetGrid};

    use super::{
        FloatPoint, PixelSize, ToolObservation, accessibility_handle_with_role, model_to_logical,
        release_from_complete_jsonl, rgb_near, select_target, unix_ns, wait_for_release,
    };
    use crate::scripted_peer::{ScriptedPeer, stopped_reply};

    fn temporary_path(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "waldo-verification-test-{label}-{}-{}",
            std::process::id(),
            unix_ns().unwrap()
        ))
    }

    fn read_value(path: &std::path::Path) -> serde_json::Value {
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
    }

    #[test]
    fn contradictory_state_requires_exactly_two_boolean_results() {
        use serde_json::json;

        let mut response = json!({"result": {"structuredContent": {"result": {
            "receipts": [{"status": "executed"}],
            "application_outcome": "inconclusive",
            "completion_evidence": {"verification_agreement": "contradictory"},
            "verification": [true, false]
        }}}});
        assert_eq!(
            super::contradictory_state_verdict(&response, None, 1, 1, true).outcome,
            "passed"
        );
        for invalid in [
            json!([false, true]),
            json!([true, true]),
            json!([true, "invalid", false]),
            json!([true, "invalid"]),
            json!([true]),
            json!([true, false, true]),
            json!(null),
        ] {
            response["result"]["structuredContent"]["result"]["verification"] = invalid;
            assert_eq!(
                super::contradictory_state_verdict(&response, None, 1, 1, true).outcome,
                "failed"
            );
        }
    }

    #[test]
    fn observation_bounds_must_cover_real_pixels_and_a_finite_rectangle() {
        use serde_json::json;

        let root = PrivateRoot::create_scratch("observation-bounds").unwrap();
        let mut png = std::io::Cursor::new(Vec::new());
        DynamicImage::new_rgba8(1, 1)
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let bounds = json!({"origin": {"x": -640.0, "y": -480.0}, "width": 640.0, "height": 480.0});
        let mut response = json!({"result": {
            "structuredContent": {"observation": {
                "id": 1, "accessibility": [], "coordinates": {
                    "logical_bounds": bounds, "source_pixels": {"width": 640, "height": 480},
                    "model_image_pixels": {"width": 1, "height": 1}
                }
            }},
            "content": [{
                "type": "image", "mimeType": "image/png",
                "data": BASE64.encode(png.into_inner())
            }]
        }});
        let parse =
            |response: &serde_json::Value| super::parse_observation(response, root.path(), "test");
        assert!(parse(&response).is_ok());
        for invalid in [
            json!({"origin": {"x": -640.0, "y": -480.0}, "width": 0.0, "height": 480.0}),
            json!({"origin": {"x": -640.0, "y": -480.0}, "width": 640.0, "height": -1.0}),
            json!({"origin": {"x": f64::MAX, "y": 0.0}, "width": f64::MAX, "height": 480.0}),
        ] {
            response["result"]["structuredContent"]["observation"]["coordinates"]["logical_bounds"] =
                invalid;
            let Err(error) = parse(&response) else {
                panic!("accepted unusable bounds")
            };
            assert!(
                error.to_string().contains("unusable coordinate bounds"),
                "{error}"
            );
        }
        let coordinates =
            &mut response["result"]["structuredContent"]["observation"]["coordinates"];
        coordinates["logical_bounds"] = bounds;
        coordinates["source_pixels"]["width"] = json!(0);
        let Err(error) = parse(&response) else {
            panic!("accepted zero source width")
        };
        assert!(
            error.to_string().contains("unusable coordinate bounds"),
            "{error}"
        );
    }

    #[test]
    fn an_observe_refusal_names_its_code_and_preserves_the_reply() {
        let root = PrivateRoot::create_scratch("observe-refusal").unwrap();
        let reply = serde_json::json!({"result": {
            "isError": true,
            "content": [{"type": "text", "text": "geometry_changed: target moved"}],
            "structuredContent": {
                "type": "error", "request_id": null,
                "error": {"code": "geometry_changed", "message": "target moved", "retryable": true}
            }
        }});
        let mut peer = ScriptedPeer::answering(root.path(), std::slice::from_ref(&reply));
        let error = super::observe_request(
            &mut peer.mcp,
            &serde_json::json!({"type": "output", "output_id": "TEST-1"}),
            root.path(),
            "initial",
            false,
            &[],
        )
        .err()
        .expect("the Observe was refused");
        assert_eq!(peer.calls(), ["observe"]);
        assert!(error.to_string().contains("geometry_changed"), "{error}");
        let mut saved = read_value(&root.path().join("initial-observe-response.json"));
        saved.as_object_mut().unwrap().remove("id");
        assert_eq!(saved, reply);
    }

    #[test]
    fn recorded_stop_requires_a_released_session_and_confirmed_cleanup() {
        use serde_json::json;

        let stopped = stopped_reply();
        let mut refused = stopped.clone();
        refused["result"]["isError"] = json!(true);
        let mut wrong_flag = stopped.clone();
        wrong_flag["result"]["isError"] = json!("false");
        let mut other_reply = stopped.clone();
        other_reply["result"]["structuredContent"]["type"] = json!("queried");
        // The MCP server marks a Stop that left something behind as an error.
        let mut limited = stopped.clone();
        limited["result"]["isError"] = json!(true);
        limited["result"]["structuredContent"]["result"]["cleanup_limitation"] =
            json!("clipboard was not restored");
        let mut empty = stopped.clone();
        empty["result"]["structuredContent"]["result"]["released_sessions"] = json!([]);
        let mut missing = stopped.clone();
        missing["result"]["structuredContent"]["result"] = json!({});
        let mut rpc_error = stopped.clone();
        rpc_error["error"] = json!({"code": -32603, "message": "internal"});
        let root = PrivateRoot::create_scratch("stop-verdict").unwrap();

        for (index, (reply, error)) in [
            (stopped, None),
            (refused, Some("Stop was refused")),
            (wrong_flag, Some("Stop was refused")),
            (other_reply, Some("Stop was refused")),
            (
                limited,
                Some("Stop could not confirm session cleanup: clipboard was not restored"),
            ),
            (empty, Some("did not release a driving session")),
            (missing, Some("invalid cleanup result")),
            (rpc_error, Some("Stop was refused")),
        ]
        .into_iter()
        .enumerate()
        {
            let directory = root.create_directory(index.to_string()).unwrap();
            let mut peer = ScriptedPeer::answering(&directory, &[reply]);
            let stopped = super::stop_and_record(&mut peer.mcp, &directory).unwrap();
            assert_eq!(peer.calls(), ["stop"]);
            assert_eq!(stopped, error.is_none());
            assert!(directory.join("stop-response.json").is_file());
            if let Some(error) = error {
                let evidence = fs::read_to_string(directory.join("stop-failure.json")).unwrap();
                assert!(evidence.contains(error), "{evidence}");
                let continuous = super::ContinuousCompletionResult {
                    outcome: "passed",
                    act_trouble: None,
                    product_stop_reason: None,
                    application_outcome: None,
                    frame_state: None,
                    settle_deadline_reached: None,
                    external_deadline_reached: false,
                    frames_at_response: 1,
                    frames_after_probe: 2,
                    independent_oracle_still_changing: true,
                    later_image_digest_changed: Some(true),
                    stop_completed_within_limit: stopped,
                };
                let following = super::run_coordinate_followups(
                    &options(&directory),
                    &mut peer.mcp,
                    &continuous,
                    &mut Vec::new(),
                );
                assert!(following.0.is_none() && following.1.is_none());
                assert!(!directory.join("transparent-interception").exists());
            }
        }
    }

    fn options(directory: &std::path::Path) -> super::Options {
        super::Options {
            evidence_directory: directory.to_path_buf(),
            waldod: directory.join("missing-waldod"),
            mcp: directory.join("missing-mcp"),
            fixture: directory.join("missing-fixture"),
            python: directory.join("missing-python"),
            seed: 0,
        }
    }

    #[test]
    fn a_failed_check_stops_unfinished_work_and_a_passed_one_does_not() {
        let root = PrivateRoot::create_scratch("stop-after-failure").unwrap();
        let passed = root.create_directory("passed").unwrap();
        let mut peer = ScriptedPeer::answering(&passed, &[stopped_reply()]);
        assert_eq!(super::stop_after_failure(Ok(7), &mut peer.mcp).unwrap(), 7);
        assert!(peer.calls().is_empty());

        // The check may have failed before anything was driven.
        let mut nothing_released = stopped_reply();
        nothing_released["result"]["structuredContent"]["result"]["released_sessions"] =
            serde_json::json!([]);
        let mut left_behind = stopped_reply();
        left_behind["result"]["isError"] = serde_json::json!(true);
        left_behind["result"]["structuredContent"]["result"]["cleanup_limitation"] =
            serde_json::json!("a key may still be held");
        for (name, reply, expected) in [
            ("nothing", nothing_released, "the check failed"),
            (
                "left-behind",
                left_behind,
                "the check failed; stopping what was left unfinished also failed: \
                 Stop could not confirm session cleanup: a key may still be held",
            ),
        ] {
            let directory = root.create_directory(name).unwrap();
            let mut peer = ScriptedPeer::answering(&directory, &[reply]);
            let error =
                super::stop_after_failure::<()>(Err("the check failed".into()), &mut peer.mcp)
                    .unwrap_err();
            assert_eq!(error.to_string(), expected);
            assert_eq!(peer.calls(), ["stop"]);
        }
    }

    #[test]
    fn a_reply_is_timed_as_it_arrives_and_not_as_it_is_taken() {
        let root = PrivateRoot::create_scratch("reply-time").unwrap();
        let mut peer = ScriptedPeer::answering(root.path(), &[stopped_reply()]);
        let id = peer
            .mcp
            .send("tools/call", serde_json::json!({"name": "stop"}))
            .unwrap();
        thread::sleep(Duration::from_millis(600));
        let taken_from = Instant::now();
        let (_, received_at) = peer
            .mcp
            .receive_timed(id, Duration::from_secs(10))
            .unwrap()
            .unwrap();
        // A machine slow enough to deliver it only now shows nothing.
        assert!(
            received_at < taken_from,
            "the reply was stamped when it was taken"
        );
    }

    #[test]
    fn every_failed_clean_up_step_is_reported() {
        super::every_step(&[("first", None), ("second", None)]).unwrap();
        let error = super::every_step(&[
            ("stopping", Some("timed out".into())),
            ("ending the fixture", None),
            ("removing files", Some("denied".into())),
        ])
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "stopping: timed out; removing files: denied"
        );
    }

    #[test]
    fn the_controllers_socket_goes_where_its_path_fits() {
        use std::os::unix::ffi::OsStrExt;

        let scratch = PrivateRoot::create_scratch("socket-path").unwrap();
        let long = scratch.create_directory("x".repeat(120)).unwrap();
        let short = PathBuf::from("/tmp");
        let runtime = super::runtime_root(&[long.clone(), short.clone()]).unwrap();
        assert_eq!(runtime.path().parent(), Some(short.as_path()));
        let socket = runtime.path().join(super::SOCKET_NAME);
        assert!(socket.as_os_str().as_bytes().len() <= 107);
        assert_eq!(fs::read_dir(&long).unwrap().count(), 0);

        let error = super::runtime_root(std::slice::from_ref(&long))
            .unwrap_err()
            .to_string();
        assert!(error.contains("set TMPDIR"), "{error}");
        assert!(error.contains(&*long.to_string_lossy()), "{error}");
    }

    #[test]
    fn the_mcp_server_is_given_the_verifiers_own_controller_by_name() {
        let command = super::mcp_command(
            std::path::Path::new("waldo-mcp"),
            std::path::Path::new("/run/wv"),
        );
        // Named outright, since a runtime directory yields to a socket named
        // in the operator's settings file.
        let socket = command
            .get_envs()
            .find(|(name, _)| *name == "WALDO_SOCKET_PATH")
            .and_then(|(_, value)| value);
        assert_eq!(
            socket,
            Some(std::ffi::OsStr::new("/run/wv/waldo/controller.sock"))
        );
    }

    /// A reply to an Act whose wait, its second action, ran out.
    fn stopped_act() -> serde_json::Value {
        serde_json::json!({"result": {"isError": true, "structuredContent": {
            "type": "acted", "result": {"stop_reason": "wait_failed", "receipts": [
                {"index": 0, "status": "executed", "error": null},
                {"index": 1, "status": "failed", "error": {
                    "code": "wait_timed_out", "message": "the process is still running"
                }},
                {"index": 2, "status": "not_executed", "error": null}
            ]}
        }}})
    }

    const STOPPED: &str = "its stop reason was wait_failed; action 2 (wait) was failed \
                           (wait_timed_out: the process is still running)";

    fn stopped_actions() -> serde_json::Value {
        serde_json::json!([{"type": "pointer_click"}, {"type": "wait"}, {"type": "capture"}])
    }

    #[test]
    fn a_failed_call_names_the_action_that_failed_and_why() {
        use serde_json::json;

        let told = |reply| super::act_failure(&reply, &stopped_actions());
        assert_eq!(told(stopped_act()).as_deref(), Some(STOPPED));

        let acted = |result: serde_json::Value| {
            json!({"result": {"isError": true, "structuredContent": {
                "type": "acted", "result": result
            }}})
        };
        for (reply, expected) in [
            (
                acted(json!({"stop_reason": "wait_failed", "receipts": [
                    {"index": 1, "status": "executed", "predicate_result": false}
                ]})),
                "action 2 (wait) was executed, with what it waited for never seen",
            ),
            (
                acted(json!({"stop_reason": "execution_failed", "receipts": [
                    {"index": 9, "status": "indeterminate"}
                ]})),
                "action 10 was indeterminate",
            ),
            (
                acted(json!({"stop_reason": "completed", "receipts": [],
                    "completion_error": {"code": "backend_failure", "message": "no frame"}})),
                "after its actions: backend_failure: no frame",
            ),
            (
                acted(json!({"receipts": []})),
                "its stop reason was missing",
            ),
            (
                json!({"result": {"isError": true, "structuredContent": {
                    "type": "error", "error": {"code": "geometry_changed", "message": "it moved"}
                }}}),
                "geometry_changed: it moved",
            ),
            (
                json!({"result": {"isError": true, "structuredContent": {
                    "type": "acted", "result": {"stop_reason": "completed"},
                    "presentation_error": {"code": "internal", "message": "too large"}
                }}}),
                "its picture was withheld: internal: too large",
            ),
            (
                json!({"error": {"message": "no such tool"}}),
                "no such tool",
            ),
            (json!({"result": {"isError": true}}), "gave no reason"),
        ] {
            let why = told(reply).unwrap();
            assert!(why.contains(expected), "{why}");
        }
        assert_eq!(
            told(json!({"result": {"structuredContent": {
                "type": "acted", "result": {"stop_reason": "completed"}
            }}})),
            None
        );
    }

    #[test]
    fn an_action_the_application_never_showed_is_told_with_what_its_act_said() {
        let error = super::reached::<()>("invoke", &stopped_act(), || Err("timed out".into()))
            .unwrap_err()
            .to_string();
        assert!(
            error.starts_with("invoke was not seen to reach the application: timed out;"),
            "{error}"
        );
        assert!(error.contains("wait_timed_out"), "{error}");
        let error = super::with_unpassed(error.into(), &["focus reported truthfully".to_owned()]);
        assert!(
            error
                .to_string()
                .ends_with("checks not passed before that: focus reported truthfully"),
            "{error}"
        );
    }

    #[test]
    fn a_circuit_that_fell_short_names_its_act_and_each_thing_it_lacked() {
        let mut result = super::contradictory_state_verdict(
            &stopped_act(),
            Some("the Act did not finish".to_owned()),
            1,
            0,
            true,
        );
        assert_eq!(result.outcome, "failed");
        let told = result.told();
        for expected in [
            "contradictory state (failed: the Act did not finish; ",
            "the application outcome was missing",
            "the verification results were None",
            "the grid did not change after the click",
        ] {
            assert!(told.contains(expected), "{told}");
        }
        assert!(!told.contains("clicks reached the grid"), "{told}");
        // An Act that stopped early fails the check though all else was there.
        result.act_trouble = None;
        assert!(!result.told().contains("did not finish"));
        let stopped = "it stopped".to_owned();
        assert_eq!(super::verdict(Some(&stopped), &[]), "failed");
        assert_eq!(super::verdict(None, &[(true, String::new())]), "passed");
    }

    #[test]
    fn a_wait_that_ran_out_leaves_the_check_to_judge_it() {
        let root = PrivateRoot::create_scratch("stopped-act").unwrap();
        let request = serde_json::json!({"arguments": {"actions": stopped_actions()}});
        let reply = super::retain_act_reply(root.path(), &stopped_act(), &request).unwrap();
        assert!(reply.observation.is_none());
        assert_eq!(
            reply.trouble.unwrap(),
            format!("the Act did not finish: {STOPPED}")
        );
        assert!(root.path().join("act-response.json").is_file());
        // A refusal is no batch, and there is nothing in it to judge.
        let refused = serde_json::json!({"result": {"isError": true, "structuredContent": {
            "error": {"code": "stale_observation"}
        }}});
        let error = super::retain_act_reply(root.path(), &refused, &request)
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("stale_observation"), "{error}");
    }

    #[test]
    fn a_failed_clean_up_is_told_beside_what_the_checks_found() {
        let cleanup = || Err("the controller is still running".into());
        let (found, error) = super::despite_cleanup(Ok(7), cleanup()).unwrap();
        assert_eq!(found, 7);
        assert_eq!(error.as_deref(), Some("the controller is still running"));
        let error = super::despite_cleanup::<()>(Err("no picture".into()), cleanup())
            .unwrap_err()
            .to_string();
        assert_eq!(
            error,
            "no picture; clean-up also failed: the controller is still running"
        );
    }

    #[test]
    fn an_idle_session_outlasts_the_circuits() {
        let command = super::controller_command(
            std::path::Path::new("waldod"),
            std::path::Path::new("/run/waldo/controller.sock"),
        )
        .unwrap();
        let seconds: u64 = command
            .get_envs()
            .find(|(name, _)| *name == "WALDO_LEASE_IDLE_TIMEOUT_SECONDS")
            .and_then(|(_, value)| value?.to_str()?.parse().ok())
            .unwrap();
        assert!(seconds >= 3600);
    }

    #[test]
    fn selected_seeded_target_stays_well_inside_its_expected_cell() {
        let grid = TargetGrid::generate(
            FixtureRect {
                x: 0,
                y: 0,
                width: 2048,
                height: 1152,
            },
            5,
            3,
            0x9c2e,
        )
        .unwrap();
        let (target, cell) = select_target(&grid);

        assert_eq!(cell.column, target.x * 5 / 2048);
        assert_eq!(cell.row, target.y * 3 / 1152);
    }

    #[test]
    fn delivered_model_pixels_map_to_the_published_logical_rectangle() {
        let observation = ToolObservation {
            id: 1,
            source: serde_json::Value::Null,
            source_pixels: PixelSize {
                width: 2560,
                height: 1440,
            },
            model_pixels: PixelSize {
                width: 2048,
                height: 1152,
            },
            logical_origin: FloatPoint { x: 2560.0, y: 0.0 },
            logical_width: 2560.0,
            logical_height: 1440.0,
            image: DynamicImage::ImageRgba8(RgbaImage::new(1, 1)),
            image_digest: String::new(),
            accessibility: Vec::new(),
        };

        let logical = model_to_logical(&observation, 1024, 576);

        assert_eq!(logical.x, 3840.0);
        assert_eq!(logical.y, 720.0);
    }

    #[test]
    fn largest_colour_region_ignores_disconnected_matching_pixels() {
        let mut image = RgbaImage::new(12, 10);
        for x in 3..9 {
            for y in 2..7 {
                image.put_pixel(x, y, Rgba([80, 90, 100, 255]));
            }
        }
        image.put_pixel(0, 0, Rgba([80, 90, 100, 255]));
        image.put_pixel(11, 9, Rgba([80, 90, 100, 255]));
        let observation = ToolObservation {
            id: 1,
            source: serde_json::Value::Null,
            source_pixels: PixelSize {
                width: 12,
                height: 10,
            },
            model_pixels: PixelSize {
                width: 12,
                height: 10,
            },
            logical_origin: FloatPoint { x: 0.0, y: 0.0 },
            logical_width: 12.0,
            logical_height: 10.0,
            image: DynamicImage::ImageRgba8(image),
            image_digest: String::new(),
            accessibility: Vec::new(),
        };

        assert_eq!(
            observation.largest_colour_region([80, 90, 100], 0),
            Some((3, 2, 8, 6))
        );
    }

    #[test]
    fn role_qualified_status_lookup_ignores_the_duplicate_label_node() {
        let observation = ToolObservation {
            id: 1,
            source: serde_json::Value::Null,
            source_pixels: PixelSize {
                width: 1,
                height: 1,
            },
            model_pixels: PixelSize {
                width: 1,
                height: 1,
            },
            logical_origin: FloatPoint { x: 0.0, y: 0.0 },
            logical_width: 1.0,
            logical_height: 1.0,
            image: DynamicImage::ImageRgba8(RgbaImage::new(1, 1)),
            image_digest: String::new(),
            accessibility: vec![
                serde_json::json!({
                    "handle": "element-9",
                    "name": "Destination digest matched",
                    "role": "checkbox",
                    "states": ["checkable"]
                }),
                serde_json::json!({
                    "handle": "element-13",
                    "name": "Destination digest matched",
                    "role": "label",
                    "states": ["visible"]
                }),
            ],
        };

        assert_eq!(
            accessibility_handle_with_role(&observation, "Destination digest matched", "checkbox")
                .unwrap(),
            "element-9"
        );
    }

    #[test]
    fn fixture_pixel_comparison_allows_only_small_capture_variance() {
        assert!(rgb_near([100, 101, 102, 255], [98, 100, 104], 3));
        assert!(!rgb_near([100, 101, 120, 255], [98, 100, 104], 3));
    }

    #[test]
    fn release_wait_ignores_a_partial_tail_but_rejects_a_malformed_complete_line() {
        let path = temporary_path("partial-jsonl");
        fs::write(
            &path,
            r#"{"kind":"target_release","recorded_at_unix_ns":1,"x":2.0,"y":3.0,"column":0,"#,
        )
        .unwrap();
        let writer_path = path.clone();
        let writer = thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            let mut file = OpenOptions::new().append(true).open(writer_path).unwrap();
            file.write_all(b"\"row\":0}\n").unwrap();
        });

        let event = wait_for_release(&path).unwrap();

        writer.join().unwrap();
        assert_eq!(event.kind, "target_release");
        assert_eq!(event.x, 2.0);
        fs::remove_file(path).unwrap();
        assert!(release_from_complete_jsonl("{not-json}").unwrap().is_none());
        assert!(release_from_complete_jsonl("{not-json}\n").is_err());
    }

    #[test]
    fn scratch_directory_is_removed_during_an_early_error_return() {
        fn fail_after_create(path: &mut PathBuf) -> Result<(), Box<dyn std::error::Error>> {
            let scratch = PrivateRoot::create_scratch("waldo-outside-in-test")?;
            *path = scratch.path().to_path_buf();
            fs::write(scratch.path().join("marker"), b"temporary")?;
            Err("forced verifier error".into())
        }

        let mut path = PathBuf::new();
        assert!(fail_after_create(&mut path).is_err());
        assert!(!path.exists());
    }

    #[test]
    fn a_shared_title_reply_that_cannot_be_read_is_kept_without_entered_text() {
        let root = PrivateRoot::create_scratch("shared-title-redaction").unwrap();
        let payload = b"sensitive entered text";
        let payloads: super::Payloads = &[("entered-text", payload)];
        // An observation with nothing in it but what was entered.
        let reply = serde_json::json!({"result": {
            "isError": false,
            "content": [{"type": "text", "text": "saw sensitive entered text"}],
            "structuredContent": {"type": "observed", "observation": {
                "accessibility": [{"text": BASE64.encode(payload)}]
            }}
        }});

        assert!(super::record_shared_title_observation(&reply, root.path(), payloads).is_err());

        let saved = fs::read_to_string(root.path().join("ambiguity-response.json")).unwrap();
        assert_eq!(saved.matches("<redacted:entered-text>").count(), 2);
        let scan = super::prove_payload_free(root.path(), payloads).unwrap();
        assert!(scan.leaks.is_empty());
        let manifest = read_value(&root.path().join("redaction-manifest.json"));
        assert_eq!(manifest[0]["raw_retained"], false);
        assert_eq!(manifest[0]["base64_retained"], false);
    }

    #[test]
    fn evidence_that_kept_a_payload_is_refused_and_named() {
        let root = PrivateRoot::create_scratch("retained-payload").unwrap();
        let payload = b"sensitive entered text";
        root.write_json("kept.json", &"sensitive entered text")
            .unwrap();

        let error = super::prove_payload_free(root.path(), &[("entered-text", payload)])
            .unwrap_err()
            .to_string();

        assert!(error.contains("entered-text in kept.json"), "{error}");
        let manifest = read_value(&root.path().join("redaction-manifest.json"));
        assert_eq!(manifest[0]["raw_retained"], true);
        assert_eq!(manifest[0]["base64_retained"], false);
        assert!(root.path().join("privacy-scan.json").is_file());
    }
}
