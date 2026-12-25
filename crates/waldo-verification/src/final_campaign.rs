use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{ChildStdin, Command, ExitStatus, Stdio},
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use niri_ipc::{
    Action as NiriAction, Request, Response, Workspace, WorkspaceReferenceArg, socket::Socket,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use waldo_protocol::{
    ActRequest, Action, LogicalPoint, ObservationId, ObserveRequest, PointerButton, Predicate,
    TextRoutePreference,
};
use waldo_verification::{
    AdmissionOutcome, CONFORMANCE_SCHEMA_VERSION, CampaignCell, CampaignOutcome, EvidenceMaturity,
    FinalCampaignRecord, FixtureEvent, FixtureState, FixtureTargetGeometry, FixtureToolkit,
    PrivacyScan, PrivateRoot, complete_fixture_events, saved_corpus_directory_name,
    scan_private_root,
};

use crate::{
    clipboard_outside_in,
    mixed_application::{self, MixedApplicationTask},
    outside_in::{
        self, ActReply, Findings, Payloads, RuntimeHarness, ToolObservation, UNFINISHED,
        after_checks, failure, focus_niri_window, keeping_findings, note_failure, observe_request,
        observe_window_without_accessibility, observe_without_accessibility, read_act_reply,
        redact_value, stop_after_failure, stop_unfinished, with_unpassed, write_json,
        write_redacted_response,
    },
    owned_process::ChildGuard,
    toolkit_fixtures::{FixtureSpec, SPECS},
    toolkit_preflight,
};

pub struct Options {
    pub evidence_directory: PathBuf,
    pub waldod: PathBuf,
    pub mcp: PathBuf,
    pub cli: PathBuf,
    pub fixture_directory: PathBuf,
    pub corpus_directory: PathBuf,
    pub plugin_manifest: PathBuf,
    pub python: PathBuf,
    pub electron: PathBuf,
    pub seed: u64,
    pub skip_legacy: bool,
}

#[derive(Debug, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FinalCampaignSummary {
    evidence_maturity: EvidenceMaturity,
    binding_shapes_settled: bool,
    corpus_schema_major: u16,
    source_commit: String,
    source_tree_clean: bool,
    coverage: FinalCampaignRecord,
    coverage_totals: CoverageTotals,
    coherent_act: Option<CoherentActEvidence>,
    mixed_application_task: MixedApplicationTask,
    /// A diagnostic run that skipped the legacy circuits, which never
    /// passes.
    legacy_circuits_skipped: bool,
    controller_runtime_removed: bool,
    controller_shutdown_error: Option<String>,
    fixture_processes_removed: bool,
    preflight_cleanup_failures: Vec<String>,
    /// Whether a fixture really received the private text the evidence is
    /// then scanned for. Without it the scan shows nothing.
    private_marker_typed: bool,
    privacy_scan: PrivacyScan,
    sensitive_payloads_retained: bool,
    failed: bool,
}

#[derive(Debug, Serialize)]
#[serde(deny_unknown_fields)]
struct CoverageTotals {
    passed: usize,
    failed: usize,
    inconclusive: usize,
    unavailable: usize,
}

#[derive(Clone, Debug, Serialize)]
#[serde(deny_unknown_fields)]
struct CoherentActEvidence {
    saved_document: String,
    saved_document_sha256: String,
    pointer_move_distinctive: bool,
    drag_distinctive: bool,
    click_distinctive: bool,
    text_distinctive: bool,
    wait_process_exited: bool,
    capture_returned: bool,
    screenshot_changed: bool,
    ordered_receipts: bool,
    application_event_count: usize,
    /// Absent where the Act returned no picture.
    final_image_sha256: Option<String>,
    fixture_process_removed: bool,
    /// What went wrong around the checks: an Act that stopped early, or a
    /// clean-up that failed.
    trouble: Vec<String>,
}

impl Findings for CoherentActEvidence {
    fn trouble(&mut self) -> &mut Vec<String> {
        &mut self.trouble
    }
}

#[derive(Debug, Serialize)]
#[serde(deny_unknown_fields)]
struct CampaignIdentity {
    source_commit: String,
    source_tree_clean: bool,
    seed: u64,
    files: Vec<FileIdentity>,
    saved_corpus: SavedCorpusIdentity,
}

#[derive(Debug, Serialize)]
#[serde(deny_unknown_fields)]
struct FileIdentity {
    name: String,
    path: String,
    sha256: String,
}

#[derive(Debug, Serialize)]
#[serde(deny_unknown_fields)]
struct SavedCorpusIdentity {
    schema_major: u16,
    deferred: Vec<String>,
    manifest_sha256: String,
    documents: Vec<FileIdentity>,
}

#[derive(Debug, Deserialize)]
struct CorpusManifest {
    schema_major: u16,
    documents: Vec<CorpusDocument>,
    deferred: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct CorpusDocument {
    name: String,
    file: String,
}

const CORPUS_ACT_DOCUMENTS: [&str; 10] = [
    "pointer",
    "keyboard-text",
    "clipboard",
    "accessibility",
    "window",
    "workspace",
    "wait-capture",
    "coherent-act",
    "invalid-order",
    "stopped-batch",
];

struct CoherentActTemplate {
    drag_button: PointerButton,
    drag_duration_ms: u32,
    click_button: PointerButton,
    click_count: u8,
    text: String,
    text_route: TextRoutePreference,
    verification: Vec<Predicate>,
}

impl CoherentActTemplate {
    fn from_request(request: ActRequest) -> Result<Self, Box<dyn std::error::Error>> {
        let [
            Action::PointerDrag {
                button: drag_button,
                duration_ms,
                ..
            },
            Action::PointerClick {
                button: click_button,
                count,
                ..
            },
            Action::PointerMoveAbsolute { .. },
            Action::Text { text, route },
            Action::Wait {
                predicate: Predicate::ProcessExited { .. },
                ..
            },
            Action::Capture { .. },
        ] = request.actions.as_slice()
        else {
            return Err("coherent-act.json must contain drag, click, move, text, process-exit wait and capture in that order".into());
        };
        Ok(Self {
            drag_button: *drag_button,
            drag_duration_ms: *duration_ms,
            click_button: *click_button,
            click_count: *count,
            text: text.clone(),
            text_route: *route,
            verification: request.verification,
        })
    }

    fn request(
        &self,
        observation: &ToolObservation,
        targets: LogicalTargets,
        wait_pid: u32,
    ) -> Result<ActRequest, serde_json::Error> {
        let position = |(x, y)| LogicalPoint { x, y };
        Ok(ActRequest {
            verification: self.verification.clone(),
            ..ActRequest::new(
                ObservationId::new(observation.id),
                vec![
                    Action::PointerDrag {
                        from: position(targets.drag_from),
                        to: position(targets.drag_to),
                        button: self.drag_button,
                        duration_ms: self.drag_duration_ms,
                    },
                    Action::PointerClick {
                        position: position(targets.entry),
                        button: self.click_button,
                        count: self.click_count,
                    },
                    // Leave the pointer here for the rest of the batch so the
                    // compositor and GTK can deliver this position.
                    Action::PointerMoveAbsolute {
                        position: position(targets.boundary_a),
                    },
                    Action::Text {
                        text: self.text.clone(),
                        route: self.text_route,
                    },
                    Action::Wait {
                        predicate: Predicate::ProcessExited { pid: wait_pid },
                        timeout_ms: 5000,
                    },
                    Action::Capture {
                        source: serde_json::from_value(observation.source.clone())?,
                    },
                ],
            )
        })
    }
}

#[derive(Clone, Copy)]
pub(crate) struct LogicalTargets {
    boundary_a: (f64, f64),
    boundary_b: (f64, f64),
    surface_origin: (f64, f64),
    surface_scale: (f64, f64),
    drag_from: (f64, f64),
    drag_to: (f64, f64),
    centre: (f64, f64),
    pub(crate) entry: (f64, f64),
}

#[derive(Debug)]
struct FixtureSegmentEvidence {
    state: FixtureState,
    /// The fixture's entry held the journey's text and no other.
    text_held: bool,
    explicit_keys_seen: bool,
    surface_buttons_seen: bool,
    relative_move_seen: bool,
    pointer_path_seen: bool,
    event_count: usize,
    /// The input Act returned one executed receipt per action, in action order.
    receipts_complete: bool,
    /// Absent where a focus Act could not be judged, which `trouble` tells.
    focus: Option<FocusMoves>,
    /// What went wrong around the checks: an Act that stopped early, or a
    /// clean-up that failed.
    trouble: Vec<String>,
}

impl Findings for FixtureSegmentEvidence {
    fn trouble(&mut self) -> &mut Vec<String> {
        &mut self.trouble
    }
}

/// Where Niri had focus around one focus Act.
#[derive(Clone, Copy, Debug, Serialize)]
struct FocusReading {
    before: Option<u64>,
    after: Option<u64>,
    target: u64,
}

/// What Niri showed of the journey's focus Acts: to another workspace, then
/// back to the fixture's window.
#[derive(Clone, Copy, Debug, Serialize)]
struct FocusMoves {
    home_workspace: u64,
    workspace: FocusReading,
    window: FocusReading,
    /// The window's workspace and the focused one once the window had focus
    /// again. A window brought to the other workspace has focus too, but
    /// focus never went back.
    window_workspace_after: Option<u64>,
    focused_workspace_after: Option<u64>,
}

/// The text every toolkit's journey types, and the evidence must not hold.
fn private_marker(seed: u64) -> String {
    format!("waldo-final-private-{seed:016x}")
}

fn marker_payload(marker: &str) -> [(&'static str, &[u8]); 1] {
    [("final-private-marker", marker.as_bytes())]
}

/// Runs the campaign. An error that keeps it from a verdict also names the
/// cells that had already failed.
pub fn run(options: Options) -> Result<FinalCampaignSummary, Box<dyn std::error::Error>> {
    let mut cells = Vec::new();
    campaign(options, &mut cells).map_err(|error| with_unpassed(error, &failed_cells(&cells)))
}

/// Each failed cell with its reason.
fn failed_cells(cells: &[CampaignCell]) -> Vec<String> {
    cells
        .iter()
        .filter(|cell| cell.outcome == CampaignOutcome::Failed)
        .map(|cell| {
            let reason = cell.reason.as_deref().unwrap_or("no reason recorded");
            format!("{} ({reason})", cell.id)
        })
        .collect()
}

fn campaign(
    options: Options,
    cells: &mut Vec<CampaignCell>,
) -> Result<FinalCampaignSummary, Box<dyn std::error::Error>> {
    let (corpus, coherent_template) = load_saved_corpus(&options.corpus_directory)?;
    let evidence = PrivateRoot::create_retained(&options.evidence_directory)?;
    let identity = campaign_identity(&options, corpus)?;
    evidence.write_json("campaign-identity.json", &identity)?;

    let admission = toolkit_preflight::run(toolkit_preflight::Options {
        evidence_directory: options.evidence_directory.join("admission"),
        fixture_directory: options.fixture_directory.clone(),
        python: options.python.clone(),
        electron: options.electron.clone(),
        seed: options.seed,
        probe_only: false,
        within_campaign: true,
    })?;

    cells.extend(admission.matrix_admission.cells.iter().map(admission_cell));

    let gtk = admission
        .toolkits
        .iter()
        .find(|toolkit| toolkit.toolkit == FixtureToolkit::Gtk);
    if !options.skip_legacy {
        run_legacy_circuits(&options, &evidence, cells, gtk)?;
    }

    let runtime_options = outside_in::Options {
        evidence_directory: options.evidence_directory.clone(),
        waldod: options.waldod.clone(),
        mcp: options.mcp.clone(),
        fixture: options.fixture_directory.join("interaction_gtk.py"),
        python: options.python.clone(),
        seed: options.seed,
    };
    let mut harness = RuntimeHarness::start_prepared(&runtime_options, evidence)?;
    cells.push(run_cli_binary(&options.cli, &harness)?);
    let mut fixture_processes_removed = admission
        .toolkits
        .iter()
        .all(|toolkit| toolkit.cleanup_complete);
    let mut private_marker_typed = false;

    for (index, spec) in SPECS.into_iter().enumerate() {
        let preflight = admission
            .toolkits
            .iter()
            .find(|toolkit| toolkit.toolkit == spec.toolkit);
        let mut cell = toolkit_journey_cell(spec, preflight);
        if cell.reason.is_some() {
            cells.push(cell);
            continue;
        }

        match run_fixture_segment(
            &options,
            &mut harness,
            spec,
            index as u64,
            &mut fixture_processes_removed,
            &mut private_marker_typed,
        ) {
            Ok(segment) => {
                let shortfall = journey_shortfall(spec, &segment);
                let mut evidence_paths = vec![
                    format!("toolkits/{}/request.json", spec.name),
                    format!("toolkits/{}/final-state.json", spec.name),
                    format!("toolkits/{}/events.json", spec.name),
                    format!("toolkits/{}/act-response.json", spec.name),
                    format!("toolkits/{}/focus-origin-observe-response.json", spec.name),
                    format!("toolkits/{}/workspace-focus-response.json", spec.name),
                    format!("toolkits/{}/workspace-focus-state.json", spec.name),
                    format!("toolkits/{}/window-focus-response.json", spec.name),
                    format!("toolkits/{}/window-focus-state.json", spec.name),
                ];
                // A focus Act that could not be judged leaves some of these out.
                evidence_paths.retain(|path| options.evidence_directory.join(path).is_file());
                cell.outcome = if shortfall.is_none() {
                    CampaignOutcome::Passed
                } else {
                    CampaignOutcome::Failed
                };
                cell.reason = shortfall;
                cell.evidence = evidence_paths;
            }
            Err(error) => {
                let failure = format!("failures/toolkit-{}.json", spec.name);
                harness
                    .evidence()
                    .write_json(&failure, &json!({"error": error.to_string()}))?;
                cell.outcome = CampaignOutcome::Failed;
                cell.reason = Some(error.to_string());
                cell.evidence = vec![failure];
            }
        }
        cells.push(cell);
    }

    let (mixed_cell, mixed_application_task, mixed_fixtures_removed) =
        mixed_application::run(&options, &mut harness, &admission.toolkits)?;
    fixture_processes_removed &= mixed_fixtures_removed;
    cells.push(mixed_cell);

    let (coherent_cell, coherent_act, coherent_fixture_removed) =
        coherent_act_cell(&options, &mut harness, gtk, &coherent_template);
    fixture_processes_removed &= coherent_fixture_removed;
    cells.push(coherent_cell);

    // A shutdown that failed fails the campaign, whose cells are still told.
    let shutdown = harness.shutdown();
    let controller_shutdown_error = failure(&shutdown);
    let mut controller_runtime_removed = false;
    if let Ok((runtime_identity, removed)) = shutdown {
        controller_runtime_removed = removed;
        write_json(
            options.evidence_directory.join("runtime-identity.json"),
            &runtime_identity,
        )?;
    }

    let coverage = finish_coverage(
        &options.evidence_directory,
        cells.clone(),
        identity.saved_corpus.schema_major,
    )?;

    let privacy_scan = scan_private_root(
        &options.evidence_directory,
        &marker_payload(&private_marker(options.seed)),
    )?;
    write_json(
        options.evidence_directory.join("privacy-scan.json"),
        &privacy_scan,
    )?;

    let summary = FinalCampaignSummary {
        evidence_maturity: EvidenceMaturity::Final,
        binding_shapes_settled: true,
        corpus_schema_major: identity.saved_corpus.schema_major,
        source_commit: identity.source_commit,
        source_tree_clean: identity.source_tree_clean,
        coverage_totals: totals(&coverage),
        coverage,
        coherent_act,
        mixed_application_task,
        legacy_circuits_skipped: options.skip_legacy,
        controller_runtime_removed,
        controller_shutdown_error,
        fixture_processes_removed,
        preflight_cleanup_failures: admission.cleanup_failures(),
        private_marker_typed,
        sensitive_payloads_retained: !privacy_scan.leaks.is_empty(),
        privacy_scan,
        failed: false,
    }
    .settled();
    write_json(options.evidence_directory.join("summary.json"), &summary)?;
    Ok(summary)
}

/// Links each failed cell to the replies it kept, checks the record and every
/// file it points at, and writes `coverage.json`.
pub(crate) fn finish_coverage(
    root: &Path,
    mut cells: Vec<CampaignCell>,
    corpus_schema_major: u16,
) -> Result<FinalCampaignRecord, Box<dyn std::error::Error>> {
    link_failed_cell_replies(root, &mut cells)?;
    let coverage = FinalCampaignRecord {
        schema_version: CONFORMANCE_SCHEMA_VERSION,
        evidence_maturity: EvidenceMaturity::Final,
        binding_shapes_settled: true,
        corpus_schema_major,
        generated_at: generated_at()?,
        cells,
    };
    coverage.validate()?;
    verify_evidence_pointers(root, &coverage.cells)?;
    write_json(root.join("coverage.json"), &coverage)?;
    Ok(coverage)
}

impl FinalCampaignSummary {
    /// Records whether the campaign failed, from everything else in it.
    fn settled(mut self) -> Self {
        self.failed = self.coverage_totals.failed > 0 || !self.problems().is_empty();
        self
    }

    /// Whatever failed the campaign outside its cells.
    fn problems(&self) -> Vec<String> {
        [
            (
                self.legacy_circuits_skipped,
                "the legacy circuits were skipped, which makes a diagnostic run",
            ),
            (
                !self.source_tree_clean,
                "the checkout had uncommitted changes",
            ),
            (
                !self.controller_runtime_removed,
                "the controller's runtime was not removed",
            ),
            (
                !self.fixture_processes_removed,
                "fixture process removal was not confirmed",
            ),
            (
                self.sensitive_payloads_retained,
                "the evidence retained a private payload",
            ),
            (
                !self.private_marker_typed,
                "no toolkit journey put the private text in its fixture, so the search \
                 of the evidence for that text shows nothing",
            ),
        ]
        .into_iter()
        .filter(|(failed, _)| *failed)
        .map(|(_, problem)| problem.to_owned())
        .chain(self.controller_shutdown_error.iter().cloned())
        .chain(self.preflight_cleanup_failures.iter().cloned())
        .collect()
    }

    /// The command's own result: an error unless the campaign passed.
    pub(crate) fn conclusion(&self) -> Result<(), String> {
        if self.failed {
            Err("final desktop conformance campaign failed; inspect retained evidence".to_owned())
        } else {
            Ok(())
        }
    }

    /// The campaign's verdict for a person: whether it passed, each
    /// toolkit's cells by outcome, the mixed-application task by name,
    /// every cell that did not pass with its reason, and whatever else
    /// failed the campaign outside its cells.
    pub(crate) fn verdict(&self, evidence_directory: &Path) -> String {
        let mut text = verdict(&self.coverage, self.failed, &self.problems());
        text.push_str(&format!(
            "Evidence: {}\n",
            evidence_directory.join("summary.json").display()
        ));
        text
    }
}

/// The toolkit a cell's fixture belongs to, by its id; the legacy circuits
/// and the coherent Act run on the GTK fixture. Cells of no one toolkit,
/// such as the environment's outputs or the CLI, belong to the desktop.
fn cell_toolkit(id: &str) -> &'static str {
    if id.starts_with("legacy-") || id == "coherent-act" {
        return "GTK";
    }
    let segments: Vec<&str> = id.split('-').collect();
    [
        ("gtk", "GTK"),
        ("qt", "Qt"),
        ("electron", "Electron"),
        ("xwayland", "XWayland"),
    ]
    .into_iter()
    .find(|(name, _)| segments.contains(name))
    .map_or("Desktop", |(_, label)| label)
}

fn outcome_word(outcome: CampaignOutcome) -> &'static str {
    match outcome {
        CampaignOutcome::Passed => "passed",
        CampaignOutcome::Failed => "failed",
        CampaignOutcome::Inconclusive => "inconclusive",
        CampaignOutcome::Unavailable => "unavailable",
    }
}

fn verdict(record: &FinalCampaignRecord, failed: bool, problems: &[String]) -> String {
    let mut text = format!(
        "Conformance campaign {}\n\n{:<10}{:>8}{:>8}{:>14}{:>13}\n",
        if failed { "FAILED" } else { "passed" },
        "",
        "passed",
        "failed",
        "inconclusive",
        "unavailable"
    );
    for group in ["GTK", "Qt", "Electron", "XWayland", "Desktop"] {
        let count = |outcome| {
            record
                .cells
                .iter()
                .filter(|cell| cell.id != mixed_application::CELL_ID)
                .filter(|cell| cell_toolkit(&cell.id) == group && cell.outcome == outcome)
                .count()
        };
        text.push_str(&format!(
            "{group:<10}{:>8}{:>8}{:>14}{:>13}\n",
            count(CampaignOutcome::Passed),
            count(CampaignOutcome::Failed),
            count(CampaignOutcome::Inconclusive),
            count(CampaignOutcome::Unavailable),
        ));
    }
    if let Some(task) = record
        .cells
        .iter()
        .find(|cell| cell.id == mixed_application::CELL_ID)
    {
        text.push_str(&format!(
            "\nMixed-application task: {}{}\n",
            outcome_word(task.outcome),
            task.reason
                .as_ref()
                .map(|reason| format!(" ({reason})"))
                .unwrap_or_default()
        ));
    }
    for outcome in [
        CampaignOutcome::Failed,
        CampaignOutcome::Inconclusive,
        CampaignOutcome::Unavailable,
    ] {
        let cells: Vec<_> = record
            .cells
            .iter()
            .filter(|cell| cell.outcome == outcome && cell.id != mixed_application::CELL_ID)
            .collect();
        if cells.is_empty() {
            continue;
        }
        text.push_str(&format!("\n{} cells:\n", outcome_word(outcome)));
        for cell in cells {
            text.push_str(&format!(
                "  {}: {}\n",
                cell.id,
                cell.reason.as_deref().unwrap_or("no reason recorded")
            ));
        }
    }
    if !problems.is_empty() {
        text.push_str("\nAlso failed:\n");
        for problem in problems {
            text.push_str(&format!("  {problem}\n"));
        }
    }
    text.push('\n');
    text
}

fn legacy_evidence_directory(name: &str) -> String {
    format!("legacy/{name}")
}

fn run_legacy_circuits(
    options: &Options,
    evidence: &PrivateRoot,
    cells: &mut Vec<CampaignCell>,
    gtk: Option<&toolkit_preflight::ToolkitPreflight>,
) -> Result<(), Box<dyn std::error::Error>> {
    let circuits = [
        (
            "coordinate-completion",
            "coordinate_grid.py",
            options.seed.wrapping_add(0x100),
            false,
        ),
        (
            "accessibility",
            "accessibility.py",
            options.seed.wrapping_add(0x200),
            false,
        ),
        (
            "clipboard",
            "clipboard_text.py",
            options.seed.wrapping_add(0x300),
            true,
        ),
    ];
    for (name, fixture, seed, clipboard) in circuits {
        let mut cell = CampaignCell {
            id: format!("legacy-{name}"),
            action_families: vec![name.to_owned()],
            outcome: CampaignOutcome::Unavailable,
            reason: None,
            final_consumers: vec!["independent outside-in application oracle".to_owned()],
            evidence: Vec::new(),
        };
        if mark_unavailable(&mut cell, gtk, "gtk") {
            cells.push(cell);
            continue;
        }
        let relative = legacy_evidence_directory(name);
        let run_options = outside_in::Options {
            evidence_directory: options.evidence_directory.join(&relative),
            waldod: options.waldod.clone(),
            mcp: options.mcp.clone(),
            fixture: options.fixture_directory.join(fixture),
            python: options.python.clone(),
            seed,
        };
        // A run returns its summary even when checks inside it failed, so
        // the summary's own acceptance decides the cell.
        let result = if clipboard {
            clipboard_outside_in::run(run_options).map(|summary| summary.failures())
        } else if name == "accessibility" {
            outside_in::run_accessibility(run_options).map(|summary| summary.failures())
        } else {
            outside_in::run(run_options).map(|summary| summary.failures())
        };
        match result {
            Ok(failures) => {
                cell.evidence.push(format!("{relative}/summary.json"));
                if failures.is_empty() {
                    cell.outcome = CampaignOutcome::Passed;
                } else {
                    cell.outcome = CampaignOutcome::Failed;
                    cell.reason = Some(format!("checks not passed: {}", failures.join("; ")));
                }
            }
            Err(error) => {
                let failure = format!("failures/legacy-{name}.json");
                evidence.write_json(&failure, &json!({"error": error.to_string()}))?;
                cell.outcome = CampaignOutcome::Failed;
                cell.reason = Some(error.to_string());
                cell.evidence.push(failure);
            }
        }
        cells.push(cell);
    }
    Ok(())
}

fn run_fixture_segment(
    options: &Options,
    harness: &mut RuntimeHarness,
    spec: FixtureSpec,
    offset: u64,
    fixture_processes_removed: &mut bool,
    private_marker_typed: &mut bool,
) -> Result<FixtureSegmentEvidence, Box<dyn std::error::Error>> {
    let seed = options.seed.wrapping_add(0x1000 + offset);
    let marker = private_marker(options.seed);
    let digest = crate::digest::sha256_bytes(marker.as_bytes())?;
    let home = focused_workspace(&niri_workspaces()?);
    let paths = fixture_paths(harness.scratch(), "toolkit", spec.name)?;
    let mut fixture = launch_fixture(options, spec, seed, &paths, harness.evidence(), "toolkit")?;
    let checks = run_fixture_checks(harness, spec, seed, &marker, &paths);
    // The text can be in the fixture though the journey failed after it.
    *private_marker_typed |= text_held(&paths.state, &digest);
    let checks = match stop_after_failure(checks, &mut harness.mcp) {
        Ok(segment) if journey_shortfall(spec, &segment).is_some() => {
            keeping_findings(Ok(segment), UNFINISHED, || {
                stop_unfinished(&mut harness.mcp)
            })
        }
        checks => checks,
    };
    // The window is still open here, which keeps the workspace it is on:
    // Niri drops an empty one that loses focus.
    let checks = keeping_findings(checks, "returning focus to where it was", || {
        home.map_or(Ok(()), return_to_workspace)
    });
    end_fixture(
        checks,
        "terminating the toolkit fixture",
        || fixture.terminate_checked(),
        fixture_processes_removed,
    )
}

/// Whether the fixture's last state has its entry holding the text of `digest`.
fn text_held(state: &Path, digest: &str) -> bool {
    fs::read(state)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<FixtureState>(&bytes).ok())
        .is_some_and(|state| state.text_sha256.as_deref() == Some(digest))
}

/// Ends a fixture whatever became of its checks, keeping what they found,
/// and records in `removed` where that could not be confirmed.
fn end_fixture<T: Findings>(
    checks: Result<T, Box<dyn std::error::Error>>,
    operation: &str,
    terminate: impl FnOnce() -> std::io::Result<()>,
    removed: &mut bool,
) -> Result<T, Box<dyn std::error::Error>> {
    keeping_findings(checks, operation, || {
        let termination = terminate();
        *removed &= termination.is_ok();
        termination.map_err(Into::into)
    })
}

/// Why a check failed: what went wrong around it, then everything it did not
/// see. `None` where there is neither.
fn fell_short(what: &str, trouble: &[String], missing: &[String]) -> Option<String> {
    let mut parts = trouble.to_vec();
    if !missing.is_empty() {
        parts.push(format!("{what} did not show: {}", missing.join("; ")));
    }
    (!parts.is_empty()).then(|| parts.join("; "))
}

/// Everything a journey lacked and all that went wrong around it, or `None`
/// where the fixture and Niri both showed the whole of it.
fn journey_shortfall(spec: FixtureSpec, segment: &FixtureSegmentEvidence) -> Option<String> {
    let counters = &segment.state.counters;
    let mut missing: Vec<String> = [
        (counters.pointer_moves >= 4, "four pointer moves"),
        (
            segment.surface_buttons_seen,
            "exactly three presses of the primary button on the surface, each then released",
        ),
        (
            segment.relative_move_seen,
            "the relative pointer move, by where the first press landed",
        ),
        (
            segment.pointer_path_seen,
            "the pointer path, by a move past its middle after the drag",
        ),
        (counters.clicks >= 2, "two clicks"),
        (counters.entry_clicks >= 1, "a click on the text entry"),
        (counters.drags >= 1, "a drag"),
        (
            !requires_scroll(spec)
                || (counters.horizontal_scrolls >= 1 && counters.vertical_scrolls >= 1),
            "a scroll each way",
        ),
        (
            segment.explicit_keys_seen,
            "the explicit key press, release and chord in order",
        ),
        (segment.text_held, "the typed text"),
        (segment.event_count >= 16, "sixteen journalled events"),
        (
            segment.receipts_complete,
            "one executed receipt for each action, in order",
        ),
    ]
    .into_iter()
    .filter(|(seen, _)| !seen)
    .map(|(_, what)| what.to_owned())
    .collect();
    match &segment.focus {
        Some(focus) => missing.extend(focus.shortfall()),
        None => missing.push("where focus went".to_owned()),
    }
    fell_short("the journey", &segment.trouble, &missing)
}

impl FocusReading {
    fn moved_to_target(&self) -> bool {
        self.before != Some(self.target) && self.after == Some(self.target)
    }
}

impl FocusMoves {
    fn shortfall(&self) -> Vec<String> {
        let mut missing = Vec::new();
        for (what, reading) in [
            ("workspace", &self.workspace),
            ("the fixture's window", &self.window),
        ] {
            if !reading.moved_to_target() {
                missing.push(format!(
                    "focus moving to {what} {} (Niri had {:?} before and {:?} after)",
                    reading.target, reading.before, reading.after
                ));
            }
        }
        let home = Some(self.home_workspace);
        if self.window_workspace_after != home || self.focused_workspace_after != home {
            missing.push(format!(
                "focus returning to workspace {} with the window still on it (the window was on \
                 {:?} and {:?} had focus)",
                self.home_workspace, self.window_workspace_after, self.focused_workspace_after
            ));
        }
        missing
    }
}

// These non-printing keys cannot be produced by the text action. They come
// after it, as Waldo sends no text behind a key that shows nothing.
const JOURNEY_KEY: &str = "F6";
const JOURNEY_CHORD_KEY: &str = "F7";

/// The explicit keys are the last that reach the entry, behind the text.
fn explicit_keys_seen(events: &[FixtureEvent]) -> Result<bool, Box<dyn std::error::Error>> {
    let digest = |key: &str| crate::digest::sha256_bytes(key.as_bytes());
    let key = digest(JOURNEY_KEY)?;
    let chord_key = digest(JOURNEY_CHORD_KEY)?;
    let control = [
        digest("Control")?,
        digest("Control_L")?,
        digest("Control_R")?,
    ];
    let unmodified: &[&str] = &[];
    let with_control: &[&str] = &["control"];
    let expected = [
        ("key_pressed", std::slice::from_ref(&key), Some(unmodified)),
        ("key_released", std::slice::from_ref(&key), Some(unmodified)),
        ("key_pressed", &control, None),
        (
            "key_pressed",
            std::slice::from_ref(&chord_key),
            Some(with_control),
        ),
        (
            "key_released",
            std::slice::from_ref(&chord_key),
            Some(with_control),
        ),
        ("key_released", &control, None),
    ];
    let mut keys = events.iter().rev().filter(|event| {
        event.control == "text-entry"
            && matches!(event.kind.as_str(), "key_pressed" | "key_released")
    });
    Ok(expected.into_iter().rev().all(|(kind, digests, modifier)| {
        keys.next().is_some_and(|event| {
            event.kind == kind
                && event
                    .logical_key_sha256
                    .as_ref()
                    .is_some_and(|sha| digests.contains(sha))
                // Toolkits disagree on modifier state on Control's own transition.
                && modifier.is_none_or(|names| event.modifiers == names)
        })
    }))
}

/// The explicit button pair, click and drag each press and release the primary
/// button on the interaction surface, and nothing else does. The text-entry
/// click has its own oracle.
fn surface_buttons_seen(events: &[FixtureEvent]) -> bool {
    /// How every fixture journals the primary button.
    const PRIMARY: Option<u32> = Some(1);
    events
        .iter()
        .filter(|event| {
            event.control == "interaction-surface"
                && matches!(event.kind.as_str(), "pointer_pressed" | "pointer_released")
        })
        .map(|event| (event.kind.as_str(), event.button))
        .eq(
            [("pointer_pressed", PRIMARY), ("pointer_released", PRIMARY)]
                .into_iter()
                .cycle()
                .take(6),
        )
}

/// The journey's relative move, in logical pixels: from the surface's far
/// corner towards its middle, and well over what a position may be out by.
const RELATIVE_MOVE: (f64, f64) = (-24.0, -18.0);

/// The first press is made where the relative move left the pointer. Its place
/// is journalled with it, while a toolkit may merge the moves before it.
fn relative_move_seen(events: &[FixtureEvent], targets: LogicalTargets) -> bool {
    let landing = (
        targets.boundary_b.0 + RELATIVE_MOVE.0,
        targets.boundary_b.1 + RELATIVE_MOVE.1,
    );
    events
        .iter()
        .find(|event| event.control == "interaction-surface" && event.kind == "pointer_pressed")
        .is_some_and(|press| near_target(press, landing, targets))
}

/// The path runs from the drag's end to the surface's centre, and nothing else
/// moves the pointer there after the last release. A move past its middle shows
/// it, since a toolkit may merge the last of them.
fn pointer_path_seen(events: &[FixtureEvent], targets: LogicalTargets) -> bool {
    let from = surface_position(targets.drag_to, targets);
    let to = surface_position(targets.centre, targets);
    let (run, rise) = (to.0 - from.0, to.1 - from.1);
    let Some(released) = events.iter().rposition(|event| {
        event.control == "interaction-surface" && event.kind == "pointer_released"
    }) else {
        return false;
    };
    events[released..]
        .iter()
        .filter(|event| event.control == "interaction-surface" && event.kind == "pointer_moved")
        .filter_map(|event| event.x.zip(event.y))
        .any(|(x, y)| {
            // How far along the path the move is, and how far to its side.
            let length = run.hypot(rise);
            let along = ((x - from.0) * run + (y - from.1) * rise) / length;
            let aside = ((x - from.0) * rise - (y - from.1) * run) / length;
            (length / 2.0..=length + 3.0).contains(&along) && aside.abs() <= 3.0
        })
}

fn run_fixture_checks(
    harness: &mut RuntimeHarness,
    spec: FixtureSpec,
    seed: u64,
    marker: &str,
    paths: &FixturePaths,
) -> Result<FixtureSegmentEvidence, Box<dyn std::error::Error>> {
    let initial = wait_for_fixture_state(&paths.state, |state| state.ready)?;
    focus_niri_window(&initial.descriptor.title)?;
    let directory = harness
        .evidence()
        .create_directory(format!("toolkits/{}", spec.name))?;
    let (window_id, workspace_id) = fixture_window(&initial.descriptor.title)?;
    make_window_floating(window_id)?;
    let (observation, targets) = observe_targets(
        harness,
        window_id,
        &initial.descriptor.title,
        &directory,
        seed,
        paths,
    )?;
    let request = json!({
        "observation_id": observation.id,
        "actions": [
            {"type": "pointer_move_absolute", "position": point(targets.boundary_a)},
            {"type": "pointer_move_absolute", "position": point(targets.boundary_b)},
            {"type": "pointer_move_relative", "delta": {"x": RELATIVE_MOVE.0, "y": RELATIVE_MOVE.1}},
            {"type": "pointer_button", "button": "primary", "state": "pressed"},
            {"type": "pointer_button", "button": "primary", "state": "released"},
            {"type": "pointer_click", "position": point(targets.centre), "button": "primary", "count": 1},
            {"type": "pointer_drag", "from": point(targets.drag_from), "to": point(targets.drag_to), "button": "primary", "duration_ms": 160},
            {"type": "pointer_path", "points": [point(targets.drag_to), point(targets.centre)], "duration_ms": 120},
            {"type": "scroll", "delta": {"x": 5.0, "y": 7.0}},
            {"type": "pointer_click", "position": point(targets.entry), "button": "primary", "count": 1},
            {"type": "text", "text": marker, "route": "virtual_keyboard"},
            {"type": "key", "key": JOURNEY_KEY, "state": "pressed"},
            {"type": "key", "key": JOURNEY_KEY, "state": "released"},
            {"type": "key_chord", "keys": ["ctrl", JOURNEY_CHORD_KEY]}
        ],
        "verification": []
    });
    harness.evidence().write_json(
        format!("toolkits/{}/request.json", spec.name),
        &without_payloads(&request, &marker_payload(marker)),
    )?;
    let prior_events = complete_fixture_events(&fs::read_to_string(&paths.events)?)?.len();
    let response = harness
        .mcp
        .call_with_timeout(
            "tools/call",
            json!({"name": "act", "arguments": request}),
            Duration::from_secs(45),
        )?
        .ok_or("toolkit Act exceeded the 45-second campaign limit")?;
    write_redacted_response(directory.join("act-response.json"), &response)?;
    let ActReply { trouble, .. } =
        read_act_reply(&response, &directory, "act-result", &request["actions"])?;
    let mut trouble = Vec::from_iter(trouble);
    let act_trouble = trouble.clone();
    let digest = crate::digest::sha256_bytes(marker.as_bytes())?;
    let state = settled_fixture_state(&paths.state, |state| {
        state.text_sha256.as_deref() == Some(digest.as_str())
            && state.counters.drags >= 1
            && (!requires_scroll(spec)
                || (state.counters.horizontal_scrolls >= 1 && state.counters.vertical_scrolls >= 1))
    })
    .or_else(|error| {
        retain_failed_fixture_oracle(harness.evidence(), spec.name, paths, &error.to_string())?;
        Err(with_unpassed(error, &act_trouble))
    })?;
    let events = settled_events(&paths.events, INPUT_REACHES_THE_JOURNAL, |events| {
        events
            .get(prior_events..)
            .map_or(Ok(true), explicit_keys_seen)
    })
    .map_err(|error| trouble.push(format!("the fixture's journal is unusable: {error}")))
    .unwrap_or_default();
    harness
        .evidence()
        .write_json(format!("toolkits/{}/final-state.json", spec.name), &state)?;
    harness
        .evidence()
        .write_json(format!("toolkits/{}/events.json", spec.name), &events)?;
    let act_events = events.get(prior_events..).unwrap_or_else(|| {
        trouble.push("the fixture's journal shrank during the Act".to_owned());
        &[]
    });
    let focus = run_compositor_actions(
        &mut harness.mcp,
        &directory,
        &initial.descriptor.title,
        window_id,
        workspace_id,
        &mut trouble,
    )
    .map_err(|error| trouble.push(format!("the focus Acts could not be judged: {error}")))
    .ok();
    Ok(FixtureSegmentEvidence {
        text_held: state.text_sha256.as_deref() == Some(digest.as_str()),
        state,
        explicit_keys_seen: explicit_keys_seen(act_events)?,
        surface_buttons_seen: surface_buttons_seen(act_events),
        relative_move_seen: relative_move_seen(act_events, targets),
        pointer_path_seen: pointer_path_seen(act_events, targets),
        event_count: events.len(),
        receipts_complete: receipts_executed_in_order(
            &response,
            request["actions"].as_array().map_or(0, Vec::len),
        ),
        focus,
        trouble,
    })
}

/// A copy of `value` to keep, with `payloads` replaced by their labels.
fn without_payloads(value: &Value, payloads: Payloads) -> Value {
    let mut kept = value.clone();
    redact_value(&mut kept, payloads);
    kept
}

fn run_compositor_actions(
    mcp: &mut outside_in::McpClient,
    directory: &Path,
    fixture_title: &str,
    window_id: u64,
    home_workspace: u64,
    trouble: &mut Vec<String>,
) -> Result<FocusMoves, Box<dyn std::error::Error>> {
    let (output, destination) = other_workspace(&niri_workspaces()?, home_workspace)?;
    // An output observation can still be captured after switching to an empty workspace.
    let observation =
        observe_without_accessibility(mcp, &output, fixture_title, directory, "focus-origin")?;
    let before = focused_workspace(&niri_workspaces()?);
    let workspace_observation = run_focus_act(
        mcp,
        directory,
        "workspace-focus",
        &observation,
        json!({
            "type": "workspace",
            "workspace_id": destination,
            "operation": {"type": "focus"}
        }),
        trouble,
    )?;
    let workspace = FocusReading {
        before,
        after: focused_workspace(&niri_workspaces()?),
        target: destination,
    };
    write_json(directory.join("workspace-focus-state.json"), &workspace)?;
    let workspace_observation = match workspace_observation {
        Some(observation) => observation,
        // The window's own focus Act can still be judged from a fresh look,
        // taken without giving the fixture focus first.
        None => observe_request(
            mcp,
            &json!({"type": "output", "output_id": output}),
            directory,
            "focus-return",
            false,
            &[],
        )?,
    };

    let before = niri_focused_window()?;
    run_focus_act(
        mcp,
        directory,
        "window-focus",
        &workspace_observation,
        json!({
            "type": "window",
            "window_id": window_id.to_string(),
            "operation": {"type": "focus"}
        }),
        trouble,
    )?;
    let moves = FocusMoves {
        home_workspace,
        workspace,
        window: FocusReading {
            before,
            after: niri_focused_window()?,
            target: window_id,
        },
        window_workspace_after: Some(fixture_window(fixture_title)?.1),
        focused_workspace_after: focused_workspace(&niri_workspaces()?),
    };
    write_json(directory.join("window-focus-state.json"), &moves)?;
    Ok(moves)
}

/// The output `home` is on, and another workspace of it to give focus to.
fn other_workspace(
    workspaces: &[Workspace],
    home: u64,
) -> Result<(String, u64), Box<dyn std::error::Error>> {
    let output = workspaces
        .iter()
        .find(|workspace| workspace.id == home)
        .and_then(|workspace| workspace.output.as_deref())
        .ok_or("Niri named no output for the fixture's workspace")?;
    let destination = workspaces
        .iter()
        .find(|workspace| workspace.id != home && workspace.output.as_deref() == Some(output))
        .ok_or_else(|| {
            format!("the toolkit journey needs another workspace on {output}, the fixture's output")
        })?;
    Ok((output.to_owned(), destination.id))
}

/// Gives focus back to the workspace that had it, where it has moved.
fn return_to_workspace(home: u64) -> Result<(), Box<dyn std::error::Error>> {
    if focused_workspace(&niri_workspaces()?) == Some(home) {
        return Ok(());
    }
    let reply = Socket::connect()?.send(Request::Action(NiriAction::FocusWorkspace {
        reference: WorkspaceReferenceArg::Id(home),
    }))??;
    if !matches!(reply, Response::Handled) {
        return Err("Niri did not acknowledge the return to the first workspace".into());
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    while focused_workspace(&niri_workspaces()?) != Some(home) {
        if Instant::now() >= deadline {
            return Err(format!("workspace {home} did not get focus back").into());
        }
        thread::sleep(Duration::from_millis(25));
    }
    Ok(())
}

/// Sends one focus Act and returns the picture it closed with, if any. One
/// that did not finish is told in `trouble`: where Niri then has focus still
/// says what it did.
fn run_focus_act(
    mcp: &mut outside_in::McpClient,
    directory: &Path,
    label: &str,
    observation: &ToolObservation,
    action: Value,
    trouble: &mut Vec<String>,
) -> Result<Option<ToolObservation>, Box<dyn std::error::Error>> {
    let actions = json!([action]);
    let response = mcp
        .call_with_timeout(
            "tools/call",
            json!({
                "name": "act",
                "arguments": {
                    "observation_id": observation.id,
                    "actions": actions,
                    "verification": []
                }
            }),
            Duration::from_secs(30),
        )?
        .ok_or_else(|| format!("{label} Act exceeded the 30-second campaign limit"))?;
    write_redacted_response(directory.join(format!("{label}-response.json")), &response)?;
    let reply = read_act_reply(&response, directory, label, &actions)?;
    match reply.trouble {
        Some(why) => trouble.push(why),
        None if !receipts_executed_in_order(&response, 1) => {
            trouble.push(format!(
                "the {label} Act did not return one executed receipt"
            ));
        }
        None => {}
    }
    Ok(reply.observation)
}

fn mark_unavailable(
    cell: &mut CampaignCell,
    preflight: Option<&toolkit_preflight::ToolkitPreflight>,
    name: &str,
) -> bool {
    if preflight.is_some_and(|toolkit| toolkit.admitted()) {
        return false;
    }
    cell.outcome = CampaignOutcome::Unavailable;
    cell.reason = Some(
        preflight
            .and_then(|toolkit| toolkit.limitation.clone())
            .unwrap_or_else(|| "fixture did not pass exact-candidate admission".to_owned()),
    );
    cell.evidence = vec![format!("admission/toolkits/{name}/result.json")];
    true
}

pub(crate) fn toolkit_journey_cell(
    spec: FixtureSpec,
    preflight: Option<&toolkit_preflight::ToolkitPreflight>,
) -> CampaignCell {
    let mut cell = CampaignCell {
        id: format!("toolkit-{}-journey", spec.name),
        action_families: toolkit_families(spec),
        outcome: CampaignOutcome::Unavailable,
        reason: None,
        final_consumers: toolkit_consumers(spec.name),
        evidence: Vec::new(),
    };
    mark_unavailable(&mut cell, preflight, spec.name);
    cell
}

/// Everything the coherent Act lacked, by name.
fn coherent_act_shortfall(evidence: &CoherentActEvidence) -> Vec<String> {
    [
        (evidence.pointer_move_distinctive, "the pointer move"),
        (evidence.drag_distinctive, "the drag"),
        (evidence.click_distinctive, "the click"),
        (evidence.text_distinctive, "the text"),
        (
            evidence.wait_process_exited,
            "the awaited process ending during the Act",
        ),
        (evidence.capture_returned, "the capture"),
        (evidence.screenshot_changed, "a changed screenshot"),
        (
            evidence.ordered_receipts,
            "one executed receipt for each action, in order",
        ),
        (
            evidence.fixture_process_removed,
            "the fixture's process removed",
        ),
    ]
    .into_iter()
    .filter(|(seen, _)| !seen)
    .map(|(_, what)| what.to_owned())
    .collect()
}

fn coherent_act_candidate(gtk: Option<&toolkit_preflight::ToolkitPreflight>) -> CampaignCell {
    let mut cell = CampaignCell {
        id: "coherent-act".to_owned(),
        action_families: [
            "pointer",
            "drag",
            "click",
            "virtual-keyboard text",
            "process-exited wait",
            "capture",
        ]
        .map(str::to_owned)
        .to_vec(),
        outcome: CampaignOutcome::Unavailable,
        reason: None,
        final_consumers: [
            "GTK event journal and digest-only state",
            "process exit state",
            "returned screenshot digest",
        ]
        .map(str::to_owned)
        .to_vec(),
        evidence: Vec::new(),
    };
    mark_unavailable(&mut cell, gtk, "gtk");
    cell
}

fn coherent_act_cell(
    options: &Options,
    harness: &mut RuntimeHarness,
    gtk: Option<&toolkit_preflight::ToolkitPreflight>,
    template: &CoherentActTemplate,
) -> (CampaignCell, Option<CoherentActEvidence>, bool) {
    let cell = coherent_act_candidate(gtk);
    if cell.reason.is_some() {
        return (cell, None, true);
    }

    let spec = SPECS
        .into_iter()
        .find(|spec| spec.toolkit == FixtureToolkit::Gtk)
        .expect("the coherent Act has a GTK fixture");
    let seed = options.seed.wrapping_add(0x2000);
    let mut fixture_removed = true;
    let mut paths = None;
    let result = (|| {
        let prepared = fixture_paths(harness.scratch(), "coherent", spec.name)?;
        let paths = paths.insert(prepared);
        let mut fixture =
            launch_fixture(options, spec, seed, paths, harness.evidence(), "coherent")?;
        let result = run_coherent_act(harness, seed, paths, template);
        let result = match stop_after_failure(result, &mut harness.mcp) {
            Ok(evidence) if !evidence.trouble.is_empty() => {
                keeping_findings(Ok(evidence), UNFINISHED, || {
                    stop_unfinished(&mut harness.mcp)
                })
            }
            result => result,
        };
        let mut evidence = end_fixture(
            result,
            "terminating the coherent Act fixture",
            || fixture.terminate_checked(),
            &mut fixture_removed,
        )?;
        evidence.fixture_process_removed = fixture_removed;
        Ok(evidence)
    })();
    let (cell, evidence) = record_coherent_act(cell, harness.evidence(), paths.as_ref(), result);
    (cell, evidence, fixture_removed)
}

fn record_coherent_act(
    mut cell: CampaignCell,
    root: &PrivateRoot,
    paths: Option<&FixturePaths>,
    result: Result<CoherentActEvidence, Box<dyn std::error::Error>>,
) -> (CampaignCell, Option<CoherentActEvidence>) {
    const RESULT: &str = "coherent-act/result.json";
    const ORACLE: [&str; 3] = [
        "coherent-act/final-state.json",
        "coherent-act/events.json",
        "coherent-act/act-response.json",
    ];
    let result = result.and_then(|evidence| {
        root.write_json(RESULT, &evidence)?;
        Ok(evidence)
    });
    match result {
        Ok(evidence) => {
            let missing = coherent_act_shortfall(&evidence);
            cell.reason = fell_short("the coherent Act", &evidence.trouble, &missing);
            cell.outcome = if cell.reason.is_none() {
                CampaignOutcome::Passed
            } else {
                CampaignOutcome::Failed
            };
            cell.evidence.push(evidence.saved_document.clone());
            cell.evidence.push(RESULT.to_owned());
            cell.evidence.extend(ORACLE.map(str::to_owned));
            (cell, Some(evidence))
        }
        Err(error) => {
            let mut reason = error.to_string();
            const FAILURE: &str = "failures/coherent-act-oracle.json";
            let retained = match paths {
                Some(paths) => retain_failed_fixture_oracle(root, "coherent-act", paths, &reason),
                None => root
                    .write_json(FAILURE, &json!({"error": reason}))
                    .map(|_| ())
                    .map_err(Into::into),
            };
            match retained {
                Ok(()) => cell.evidence.push(FAILURE.to_owned()),
                Err(error) => {
                    reason = format!("{reason}; retaining the fixture oracle also failed: {error}")
                }
            }
            cell.outcome = CampaignOutcome::Failed;
            cell.reason = Some(reason);
            cell.evidence.extend(
                ORACLE
                    .into_iter()
                    .filter(|path| {
                        root.path()
                            .join(path)
                            .symlink_metadata()
                            .is_ok_and(|metadata| metadata.is_file())
                    })
                    .map(str::to_owned),
            );
            if cell.evidence.is_empty() {
                // Admission is recorded even where the circuit could not write its own evidence.
                cell.evidence
                    .push("admission/toolkits/gtk/result.json".to_owned());
            }
            (cell, None)
        }
    }
}

fn run_coherent_act(
    harness: &mut RuntimeHarness,
    seed: u64,
    paths: &FixturePaths,
    template: &CoherentActTemplate,
) -> Result<CoherentActEvidence, Box<dyn std::error::Error>> {
    let initial = wait_for_fixture_state(&paths.state, |state| state.ready)?;
    focus_niri_window(&initial.descriptor.title)?;
    let directory = harness.evidence().create_directory("coherent-act")?;
    let (window_id, _) = fixture_window(&initial.descriptor.title)?;
    make_window_floating(window_id)?;
    let (observation, targets) = observe_targets(
        harness,
        window_id,
        &initial.descriptor.title,
        &directory,
        seed,
        paths,
    )?;

    let mut wait_process = ChildGuard::spawn(&mut wait_command())?;
    let wait_trigger = wait_process
        .child
        .stdin
        .take()
        .ok_or("wait process has no stdin")?;
    let wait_pid = wait_process.child.id();
    let wait_reaper = reap_in_background(wait_process);
    let sent = (|mut trigger: ChildStdin| {
        let request = template.request(&observation, targets, wait_pid)?;
        let saved_document = format!(
            "saved/{}/coherent-act-exact.json",
            saved_corpus_directory_name()
        );
        let actions = serde_json::to_value(&request.actions)?;
        let saved_path = harness.evidence().write_json(&saved_document, &request)?;
        let saved_document_sha256 = crate::digest::sha256_bytes(&fs::read(&saved_path)?)?;
        let prior_events = complete_fixture_events(&fs::read_to_string(&paths.events)?)?.len();
        let sent_at = Instant::now();
        let id = harness
            .mcp
            .send("tools/call", json!({"name": "act", "arguments": request}))?;
        trigger.write_all(b"\n")?;
        drop(trigger);
        let (response, received_at) = harness
            .mcp
            .receive_timed(id, Duration::from_secs(45))?
            .ok_or("coherent Act exceeded the 45-second campaign limit")?;
        write_redacted_response(directory.join("act-response.json"), &response)?;
        Ok((
            response,
            actions,
            saved_document,
            saved_document_sha256,
            prior_events,
            sent_at,
            received_at,
        ))
    })(wait_trigger);
    let mut reaped_at = None;
    let reaping = || -> Result<(), Box<dyn std::error::Error>> {
        let (status, observed_at) = wait_reaper
            .join()
            .map_err(|_| "wait-process reaper thread panicked")??;
        if !status.success() {
            return Err(format!("coherent Act wait process exited with {status}").into());
        }
        reaped_at = Some(observed_at);
        Ok(())
    };
    const REAPING: &str = "reaping the coherent Act wait process";
    let (
        response,
        actions,
        saved_document,
        saved_document_sha256,
        prior_events,
        sent_at,
        received_at,
    ) = match sent {
        Ok(sent) => sent,
        Err(error) => return after_checks(Err(error), REAPING, reaping),
    };
    let mut trouble = Vec::new();
    note_failure(&mut trouble, REAPING, reaping());
    let reply = read_act_reply(&response, &directory, "act-result", &actions)?;
    trouble.extend(reply.trouble);
    let final_image = reply
        .observation
        .as_ref()
        .map(|observation| observation.image_digest().to_owned());
    let text_digest = crate::digest::sha256_bytes(template.text.as_bytes())?;
    let state = settled_fixture_state(&paths.state, |state| {
        state.text_sha256.as_deref() == Some(text_digest.as_str())
            && state.counters.drags >= 1
            && state.counters.entry_clicks >= 1
    })
    .map_err(|error| with_unpassed(error, &trouble))?;
    harness
        .evidence()
        .write_json("coherent-act/final-state.json", &state)?;
    let (events, pointer_move_distinctive) = wait_for_standalone_move(
        &paths.events,
        prior_events,
        targets,
        INPUT_REACHES_THE_JOURNAL,
    )
    .map_err(|error| trouble.push(format!("the fixture's journal is unusable: {error}")))
    .unwrap_or_default();
    harness
        .evidence()
        .write_json("coherent-act/events.json", &events)?;

    Ok(CoherentActEvidence {
        saved_document,
        saved_document_sha256,
        pointer_move_distinctive,
        drag_distinctive: state.counters.drags >= 1,
        click_distinctive: state.counters.entry_clicks >= 1,
        text_distinctive: state.text_sha256.as_deref() == Some(text_digest.as_str()),
        wait_process_exited: confirmed_exit(&response, sent_at, reaped_at, received_at),
        // The explicit Capture has its own screencopy receipt, apart from
        // the observation every Act returns.
        capture_returned: receipt(&response, 5)["route"] == "screencopy" && final_image.is_some(),
        screenshot_changed: final_image
            .as_deref()
            .is_some_and(|image| image != observation.image_digest()),
        ordered_receipts: receipts_executed_in_order(&response, 6),
        application_event_count: events.len(),
        final_image_sha256: final_image,
        fixture_process_removed: false,
        trouble,
    })
}

/// Waits for a process on a thread of its own, so that when it ended is known
/// to the moment and not only once somebody asks.
fn reap_in_background(
    mut process: ChildGuard,
) -> JoinHandle<std::io::Result<(ExitStatus, Instant)>> {
    thread::spawn(move || {
        let status = process.child.wait()?;
        Ok((status, Instant::now()))
    })
}

/// How long an Act's last input may take to reach the fixture's journal after
/// the Act has returned.
const INPUT_REACHES_THE_JOURNAL: Duration = Duration::from_secs(10);

/// The fixture's journal once `settled` holds of it, or as it is after
/// `limit`.
fn settled_events(
    journal: &Path,
    limit: Duration,
    settled: impl Fn(&[FixtureEvent]) -> Result<bool, Box<dyn std::error::Error>>,
) -> Result<Vec<FixtureEvent>, Box<dyn std::error::Error>> {
    let deadline = Instant::now() + limit;
    loop {
        let events = complete_fixture_events(&fs::read_to_string(journal)?)?;
        if settled(&events)? || Instant::now() >= deadline {
            return Ok(events);
        }
        thread::sleep(Duration::from_millis(25));
    }
}

/// Reads the journal past `prior_events` until it shows the coherent Act's
/// pointer move, or until `limit`. Returns what the journal held and whether
/// the move was in it.
fn wait_for_standalone_move(
    journal: &Path,
    prior_events: usize,
    targets: LogicalTargets,
    limit: Duration,
) -> Result<(Vec<FixtureEvent>, bool), Box<dyn std::error::Error>> {
    let mut events = settled_events(journal, limit, |events| {
        Ok(events
            .get(prior_events..)
            .is_none_or(|events| standalone_move_seen(events, targets)))
    })?;
    if events.len() < prior_events {
        return Err("GTK fixture event journal shrank during the coherent Act".into());
    }
    let events = events.split_off(prior_events);
    let move_seen = standalone_move_seen(&events, targets);
    Ok((events, move_seen))
}

/// The Wait must report success and the verifier must have reaped the process
/// during the Act. Once reaped, the PID no longer appears in the process table.
fn confirmed_exit(
    response: &Value,
    sent_at: Instant,
    reaped_at: Option<Instant>,
    received_at: Instant,
) -> bool {
    receipt(response, 4)["predicate_result"] == true
        && reaped_at.is_some_and(|reaped_at| sent_at < reaped_at && reaped_at < received_at)
}

/// A desktop's logical point as the fixtures journal it, whose origin is the
/// surface's painted region.
fn surface_position(point: (f64, f64), targets: LogicalTargets) -> (f64, f64) {
    (
        (point.0 - targets.surface_origin.0) / targets.surface_scale.0,
        (point.1 - targets.surface_origin.1) / targets.surface_scale.1,
    )
}

/// Whether an event was journalled at `point`, a logical point of the desktop.
fn near_target(event: &FixtureEvent, point: (f64, f64), targets: LogicalTargets) -> bool {
    let (x, y) = surface_position(point, targets);
    event.x.zip(event.y).is_some_and(|(actual_x, actual_y)| {
        (actual_x - x).abs() <= 3.0 && (actual_y - y).abs() <= 3.0
    })
}

fn standalone_move_seen(events: &[FixtureEvent], targets: LogicalTargets) -> bool {
    let near = |event: &FixtureEvent, point| near_target(event, point, targets);
    let mut events = events.iter();
    let drag_started_at_target = events
        .find(|event| event.control == "interaction-surface" && event.kind == "pointer_pressed")
        .is_some_and(|press| near(press, targets.drag_from));
    drag_started_at_target
        && events.any(|event| event.control == "text-entry" && event.kind == "pointer_pressed")
        && events
            .rfind(|event| {
                event.control == "interaction-surface"
                    && matches!(
                        event.kind.as_str(),
                        "pointer_entered" | "pointer_moved" | "pointer_left"
                    )
            })
            .is_some_and(|event| near(event, targets.boundary_a))
}

pub(crate) struct FixturePaths {
    pub(crate) state: PathBuf,
    events: PathBuf,
    control: PathBuf,
}

pub(crate) fn fixture_paths(
    scratch: &PrivateRoot,
    group: &str,
    name: &str,
) -> Result<FixturePaths, Box<dyn std::error::Error>> {
    let directory = scratch.create_directory(format!("fixtures/{group}/{name}"))?;
    let control = directory.join("control.json");
    write_json(control.clone(), &json!({"sequence": 0}))?;
    Ok(FixturePaths {
        state: directory.join("state.json"),
        events: directory.join("events.jsonl"),
        control,
    })
}

/// Launches a fixture for the `group` phase, its diagnostic output kept in
/// `fixture-output/<group>-<name>.log` under the evidence rather than
/// written among the campaign's own.
pub(crate) fn launch_fixture(
    options: &Options,
    spec: FixtureSpec,
    seed: u64,
    paths: &FixturePaths,
    evidence: &PrivateRoot,
    group: &str,
) -> Result<ChildGuard, Box<dyn std::error::Error>> {
    let log = evidence.create_file(format!("fixture-output/{group}-{}.log", spec.name))?;
    Ok(ChildGuard::spawn_group(
        spec.command(
            &options.fixture_directory,
            &options.python,
            &options.electron,
            seed,
        )
        .args(["--state", path_text(&paths.state)?])
        .args(["--events", path_text(&paths.events)?])
        .args(["--control", path_text(&paths.control)?])
        .stderr(log),
    )?)
}

pub(crate) fn wait_for_fixture_state(
    path: &Path,
    predicate: impl Fn(&FixtureState) -> bool,
) -> Result<FixtureState, Box<dyn std::error::Error>> {
    Ok(crate::fixture_poll::poll_json(
        path,
        Duration::from_secs(10),
        Duration::from_millis(25),
        predicate,
    )?)
}

/// The fixture's state once it satisfies `predicate`, or its last one where
/// it never does, for the check to judge.
fn settled_fixture_state(
    path: &Path,
    predicate: impl Fn(&FixtureState) -> bool,
) -> Result<FixtureState, Box<dyn std::error::Error>> {
    wait_for_fixture_state(path, predicate)
        .or_else(|_| Ok(serde_json::from_slice(&fs::read(path)?)?))
}

/// Observes the fixture's window until two observations in a row find its
/// surface at the same place on the desktop, then plans the journey's
/// targets in the last. A window Niri is still moving into its floating
/// place shows a clipped or shifted surface, or cannot be captured at all
/// while it lies partly outside the output, and targets planned on it
/// land beside the controls; such an observation is taken again until the
/// wait ends.
pub(crate) fn observe_targets(
    harness: &mut RuntimeHarness,
    window_id: u64,
    title: &str,
    directory: &Path,
    seed: u64,
    paths: &FixturePaths,
) -> Result<(ToolObservation, LogicalTargets), Box<dyn std::error::Error>> {
    // Each observation captures and encodes the window, which takes a
    // second or more in a debug build, so the wait allows several.
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut previous = None;
    loop {
        let found = observe_window_without_accessibility(
            &mut harness.mcp,
            &window_id.to_string(),
            title,
            directory,
            "initial",
        )
        .and_then(|observation| {
            let region = surface_region(&observation, seed)?;
            Ok((observation, region))
        });
        // The region is compared where it lies on the desktop, since a
        // window crop moves with the window and keeps the surface at the
        // same place in its own image.
        let placed = found.as_ref().ok().map(|(observation, region)| {
            let (min_x, min_y, max_x, max_y) = *region;
            (
                observation.model_to_logical_point(min_x, min_y),
                observation.model_to_logical_point(max_x, max_y),
            )
        });
        if let Ok((observation, region)) = &found
            && placed.is_some()
            && previous == placed
        {
            let state =
                wait_for_fixture_state(&paths.state, |state| state.target_geometry.is_some())?;
            let geometry = state
                .target_geometry
                .ok_or("the fixture published no target geometry")?;
            let targets = targets(observation, *region, &geometry)?;
            return found.map(|(observation, _)| (observation, targets));
        }
        if Instant::now() >= deadline {
            let (_, region) = found?;
            return Err(format!(
                "the fixture surface was still moving after 20 seconds: found at {previous:?}, then at {placed:?} (model region {region:?})"
            )
            .into());
        }
        previous = placed;
    }
}

/// The surface's painted region in an observation's model image, as
/// `(min_x, min_y, max_x, max_y)` inclusive: the largest connected area of
/// the seeded colour, at the smallest tolerance giving one large enough to
/// aim inside. A region that reaches the image's bottom edge is refused,
/// since the surface's lower edge, which the entry is placed from, is not
/// in view.
fn surface_region(
    observation: &ToolObservation,
    seed: u64,
) -> Result<(u32, u32, u32, u32), Box<dyn std::error::Error>> {
    // The fixtures paint the same colour; reducing the seed first keeps the
    // arithmetic exact in every language they are written in.
    let reduced = seed % 192;
    let expected = [
        (32 + reduced * 17 % 192) as u8,
        (32 + reduced * 29 % 192) as u8,
        (32 + reduced * 43 % 192) as u8,
    ];
    let region = (0..=96)
        .step_by(8)
        .filter_map(|tolerance| observation.largest_colour_region(expected, tolerance))
        .find(|(min_x, min_y, max_x, max_y)| {
            max_x.saturating_sub(*min_x) >= 160 && max_y.saturating_sub(*min_y) >= 80
        })
        .ok_or_else(|| {
            let (closest, distance, x, y) = observation.closest_colour(expected);
            format!(
                "fixture surface colour {expected:?} had no safe connected region through tolerance 96; closest delivered RGBA {closest:?} had max-channel distance {distance} at ({x},{y})"
            )
        })?;
    if region.3 + 1 >= observation.model_dimensions().1 {
        return Err("the fixture surface reaches the bottom of the observed window, so the entry below it is not in view".into());
    }
    Ok(region)
}

/// Plans the journey's targets inside the surface's observed `region`, and
/// the entry at the offset `geometry` gives it from the surface's bottom
/// centre: every fixture stacks the entry under the surface, so that offset
/// holds whatever size the window is given. The offset is in the fixture's
/// own pixels, so it is scaled by the size the surface is observed at
/// against the size the fixture published, which differ where the fixture
/// renders at another scale than the desktop's logical one.
fn targets(
    observation: &ToolObservation,
    region: (u32, u32, u32, u32),
    geometry: &FixtureTargetGeometry,
) -> Result<LogicalTargets, Box<dyn std::error::Error>> {
    let (min_x, min_y, max_x, max_y) = region;
    let width = max_x - min_x;
    let height = max_y - min_y;
    let logical = |x, y| observation.model_to_logical_point(x, y);
    let (surface, entry) = (geometry.surface, geometry.entry);
    let bottom_centre = logical(min_x + width / 2, max_y + 1);
    let (observed_left, observed_top) = logical(min_x, min_y);
    let (observed_right, observed_bottom) = logical(max_x + 1, max_y + 1);
    let scale = (
        (observed_right - observed_left) / surface.width,
        (observed_bottom - observed_top) / surface.height,
    );
    let entry_target = (
        bottom_centre.0
            + scale.0 * ((entry.x + entry.width / 2.0) - (surface.x + surface.width / 2.0)),
        bottom_centre.1 + scale.1 * ((entry.y + entry.height / 2.0) - (surface.y + surface.height)),
    );
    let (origin_x, origin_y) = logical(0, 0);
    let (end_x, end_y) = {
        let (width, height) = observation.model_dimensions();
        logical(width, height)
    };
    if !(origin_x..end_x).contains(&entry_target.0) || !(origin_y..end_y).contains(&entry_target.1)
    {
        return Err(format!(
            "the fixture entry's centre {entry_target:?} lies outside the observed window"
        )
        .into());
    }
    Ok(LogicalTargets {
        boundary_a: logical(min_x + 5, min_y + 5),
        boundary_b: logical(max_x - 5, max_y - 5),
        surface_origin: (observed_left, observed_top),
        surface_scale: scale,
        drag_from: logical(min_x + width / 3, min_y + height / 2),
        drag_to: logical(min_x + width * 2 / 3, min_y + height / 2 + height / 8),
        centre: logical(min_x + width / 2, min_y + height / 2),
        entry: entry_target,
    })
}

fn retain_failed_fixture_oracle(
    evidence: &PrivateRoot,
    label: &str,
    paths: &FixturePaths,
    error: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    // A state or event log that cannot be read is retained as the reason,
    // not as an absent oracle.
    let state = match fs::read(&paths.state) {
        Ok(bytes) => match serde_json::from_slice::<FixtureState>(&bytes) {
            Ok(state) => serde_json::to_value(state)?,
            Err(error) => json!({"unreadable": format!("invalid state JSON: {error}")}),
        },
        Err(error) => json!({"unreadable": format!("cannot read state: {error}")}),
    };
    let events = match fs::read_to_string(&paths.events) {
        Ok(body) => match complete_fixture_events(&body) {
            Ok(events) => serde_json::to_value(events)?,
            Err(error) => json!({"unreadable": format!("invalid event log: {error}")}),
        },
        Err(error) => json!({"unreadable": format!("cannot read event log: {error}")}),
    };
    evidence.write_json(
        format!("failures/{label}-oracle.json"),
        &json!({"error": error, "state": state, "events": events}),
    )?;
    Ok(())
}

pub(crate) fn point(value: (f64, f64)) -> Value {
    json!({"x": value.0, "y": value.1})
}

/// The Niri window and workspace ids of the one window titled `title`.
pub(crate) fn fixture_window(title: &str) -> Result<(u64, u64), Box<dyn std::error::Error>> {
    let mut socket = Socket::connect()?;
    let Response::Windows(windows) = socket.send(Request::Windows)?? else {
        return Err("Niri returned an unexpected response to Windows".into());
    };
    let matches = windows
        .into_iter()
        .filter(|window| window.title.as_deref() == Some(title))
        .collect::<Vec<_>>();
    let [window] = matches.as_slice() else {
        return Err(format!("expected one Niri fixture window titled {title:?}").into());
    };
    let workspace_id = window
        .workspace_id
        .ok_or("fixture window has no Niri workspace id")?;
    Ok((window.id, workspace_id))
}

fn niri_focused_window() -> Result<Option<u64>, Box<dyn std::error::Error>> {
    let mut socket = Socket::connect()?;
    let Response::FocusedWindow(window) = socket.send(Request::FocusedWindow)?? else {
        return Err("Niri returned an unexpected response to FocusedWindow".into());
    };
    Ok(window.map(|window| window.id))
}

fn niri_workspaces() -> Result<Vec<Workspace>, Box<dyn std::error::Error>> {
    let mut socket = Socket::connect()?;
    let Response::Workspaces(workspaces) = socket.send(Request::Workspaces)?? else {
        return Err("Niri returned an unexpected response to Workspaces".into());
    };
    Ok(workspaces)
}

fn focused_workspace(workspaces: &[Workspace]) -> Option<u64> {
    workspaces
        .iter()
        .find(|workspace| workspace.is_focused)
        .map(|workspace| workspace.id)
}

pub(crate) fn make_window_floating(window_id: u64) -> Result<(), Box<dyn std::error::Error>> {
    let mut socket = Socket::connect()?;
    let reply = socket.send(Request::Action(NiriAction::MoveWindowToFloating {
        id: Some(window_id),
    }))??;
    if !matches!(reply, Response::Handled) {
        return Err("Niri did not acknowledge moving the fixture window to floating".into());
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let mut socket = Socket::connect()?;
        let Response::Windows(windows) = socket.send(Request::Windows)?? else {
            return Err("Niri returned an unexpected response to Windows".into());
        };
        if windows
            .iter()
            .any(|window| window.id == window_id && window.is_floating)
        {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err("fixture window did not become floating before capture".into());
        }
        thread::sleep(Duration::from_millis(25));
    }
}

fn receipt(response: &Value, index: usize) -> &Value {
    &response["result"]["structuredContent"]["result"]["receipts"][index]
}

/// Whether an Act returned exactly `actions` receipts, each executed and
/// carrying its action's index in order.
pub(crate) fn receipts_executed_in_order(response: &Value, actions: usize) -> bool {
    response["result"]["structuredContent"]["result"]["receipts"]
        .as_array()
        .is_some_and(|receipts| {
            receipts.len() == actions
                && receipts.iter().enumerate().all(|(index, receipt)| {
                    receipt["index"] == index && receipt["status"] == "executed"
                })
        })
}

/// Runs the supplied CLI binary itself: its schema must be the protocol's,
/// and a Query against the campaign's controller must succeed.
fn run_cli_binary(
    cli: &Path,
    harness: &RuntimeHarness,
) -> Result<CampaignCell, Box<dyn std::error::Error>> {
    let run = |arguments: &[&str]| -> Result<(bool, Value), Box<dyn std::error::Error>> {
        let output = Command::new(cli).args(arguments).output()?;
        let value = serde_json::from_slice(&output.stdout).unwrap_or(Value::Null);
        Ok((output.status.success(), value))
    };
    let socket = harness.socket();
    let socket = path_text(&socket)?;
    let (schema_ok, schema) = run(&["schema"])?;
    let (query_ok, query) = run(&["--socket", socket, "--desktop", "live", "query"])?;
    harness
        .evidence()
        .write_json("cli/schema-major.json", &schema["schema_major"])?;
    harness
        .evidence()
        .write_json("cli/query.json", &query["type"])?;
    let failures: Vec<&str> = [
        (
            schema_ok && schema["schema_major"] == waldo_protocol::SCHEMA_MAJOR_VERSION,
            "waldo schema did not report the protocol's schema major",
        ),
        (
            query_ok && query["type"] == "queried",
            "waldo query against the campaign controller did not succeed",
        ),
    ]
    .into_iter()
    .filter(|(passed, _)| !passed)
    .map(|(_, failure)| failure)
    .collect();
    Ok(CampaignCell {
        id: "cli-binary".to_owned(),
        action_families: vec!["schema".to_owned(), "query".to_owned()],
        outcome: if failures.is_empty() {
            CampaignOutcome::Passed
        } else {
            CampaignOutcome::Failed
        },
        reason: (!failures.is_empty()).then(|| failures.join("; ")),
        final_consumers: vec!["the supplied waldo binary's output".to_owned()],
        evidence: vec![
            "cli/schema-major.json".to_owned(),
            "cli/query.json".to_owned(),
        ],
    })
}

fn load_saved_corpus(
    directory: &Path,
) -> Result<(SavedCorpusIdentity, CoherentActTemplate), Box<dyn std::error::Error>> {
    let manifest_path = directory.join("manifest.json");
    let manifest_bytes = read_corpus_file(&manifest_path)?;
    let manifest: CorpusManifest = serde_json::from_slice(&manifest_bytes)?;
    if manifest.schema_major != waldo_protocol::SCHEMA_MAJOR_VERSION
        || manifest.deferred != ["mcp-handover"]
    {
        return Err(format!(
            "saved corpus is not the settled {} corpus with MCP handover deferred",
            saved_corpus_directory_name()
        )
        .into());
    }

    let mut missing = BTreeSet::from(CORPUS_ACT_DOCUMENTS);
    for document in &manifest.documents {
        if !missing.remove(document.name.as_str()) {
            return Err(format!("unexpected or duplicate saved request {}", document.name).into());
        }
        if document.file != format!("{}.json", document.name) {
            return Err(format!("invalid file name for saved request {}", document.name).into());
        }
    }
    if !missing.is_empty() {
        return Err(format!("saved corpus is missing requests: {missing:?}").into());
    }

    let observe_path = directory.join("observe.json");
    let observe_bytes = read_corpus_file(&observe_path)?;
    serde_json::from_slice::<ObserveRequest>(&observe_bytes)
        .map_err(|error| format!("invalid saved request {}: {error}", observe_path.display()))?;
    let mut documents = vec![file_identity_from_bytes(
        "observe",
        &observe_path,
        &observe_bytes,
    )?];
    let mut coherent = None;
    for document in manifest.documents {
        let path = directory.join(&document.file);
        let bytes = read_corpus_file(&path)?;
        let request: ActRequest = serde_json::from_slice(&bytes)
            .map_err(|error| format!("invalid saved request {}: {error}", path.display()))?;
        if document.name == "coherent-act" {
            coherent = Some(CoherentActTemplate::from_request(request)?);
        }
        documents.push(file_identity_from_bytes(&document.name, &path, &bytes)?);
    }
    let identity = SavedCorpusIdentity {
        schema_major: manifest.schema_major,
        deferred: manifest.deferred,
        manifest_sha256: crate::digest::sha256_bytes(&manifest_bytes)?,
        documents,
    };
    Ok((
        identity,
        coherent.ok_or("saved corpus lacks a coherent Act request")?,
    ))
}

fn read_corpus_file(path: &Path) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let file_error = |error| format!("reading saved corpus file {}: {error}", path.display());
    let metadata = fs::symlink_metadata(path).map_err(file_error)?;
    if !metadata.is_file() {
        return Err(format!("saved corpus file {} is not a regular file", path.display()).into());
    }
    Ok(fs::read(path).map_err(file_error)?)
}

fn campaign_identity(
    options: &Options,
    saved_corpus: SavedCorpusIdentity,
) -> Result<CampaignIdentity, Box<dyn std::error::Error>> {
    let mut files = vec![
        file_identity("waldod", &options.waldod)?,
        file_identity("waldo-mcp", &options.mcp)?,
        file_identity("waldo-cli", &options.cli)?,
        file_identity("plugin-manifest", &options.plugin_manifest)?,
        file_identity("waldo-verification", &std::env::current_exe()?)?,
    ];
    for spec in SPECS {
        files.push(file_identity(
            &format!("{}-fixture", spec.name),
            &options.fixture_directory.join(spec.script),
        )?);
    }
    files.push(file_identity(
        "interaction-common",
        &options.fixture_directory.join("interaction_common.py"),
    )?);
    files.push(file_identity(
        "electron-html",
        &options.fixture_directory.join("interaction_electron.html"),
    )?);
    Ok(CampaignIdentity {
        source_commit: git_output(&["rev-parse", "HEAD"])?,
        source_tree_clean: git_output(&["status", "--porcelain"])?.is_empty(),
        seed: options.seed,
        files,
        saved_corpus,
    })
}

fn file_identity(name: &str, path: &Path) -> Result<FileIdentity, Box<dyn std::error::Error>> {
    file_identity_from_bytes(name, path, &fs::read(path)?)
}

fn file_identity_from_bytes(
    name: &str,
    path: &Path,
    bytes: &[u8],
) -> Result<FileIdentity, Box<dyn std::error::Error>> {
    Ok(FileIdentity {
        name: name.to_owned(),
        path: path.display().to_string(),
        sha256: crate::digest::sha256_bytes(bytes)?,
    })
}

fn git_output(arguments: &[&str]) -> Result<String, Box<dyn std::error::Error>> {
    let output = Command::new("git").args(arguments).output()?;
    if !output.status.success() {
        return Err(format!("git {} failed", arguments.join(" ")).into());
    }
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

fn admission_cell(cell: &waldo_verification::MatrixCellAdmission) -> CampaignCell {
    CampaignCell {
        id: format!("environment-{}-{}", cell.dimension, cell.value),
        action_families: vec!["environment admission".to_owned()],
        outcome: if cell.outcome == AdmissionOutcome::Available {
            CampaignOutcome::Passed
        } else {
            CampaignOutcome::Unavailable
        },
        reason: cell.reason.clone(),
        final_consumers: vec!["runtime-discovered environment state".to_owned()],
        evidence: cell
            .evidence
            .iter()
            .map(|path| format!("admission/{path}"))
            .collect(),
    }
}

fn toolkit_families(spec: FixtureSpec) -> Vec<String> {
    let mut families = vec![
        "pointer absolute/relative/button/click/drag/path",
        "key press/release and chord",
        "virtual-keyboard text",
        "window focus",
        "workspace focus",
        "boundary and model-image mapping",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect::<Vec<_>>();
    if requires_scroll(spec) {
        families.push("horizontal and vertical scroll".to_owned());
    }
    families
}

fn requires_scroll(spec: FixtureSpec) -> bool {
    matches!(spec.toolkit, FixtureToolkit::Gtk | FixtureToolkit::Qt)
}

fn toolkit_consumers(name: &str) -> Vec<String> {
    vec![
        format!("{name} application event journal"),
        format!("{name} digest-only application state"),
        "Niri window/workspace state".to_owned(),
        "returned screenshot coordinates".to_owned(),
    ]
}

/// Includes retained replies even when parsing failed before a segment or step
/// returned its evidence list.
fn link_failed_cell_replies(
    root: &Path,
    cells: &mut [CampaignCell],
) -> Result<(), Box<dyn std::error::Error>> {
    for cell in cells
        .iter_mut()
        .filter(|cell| cell.outcome == CampaignOutcome::Failed)
    {
        let directory = match cell.id.as_str() {
            mixed_application::CELL_ID => Some(mixed_application::DIRECTORY.to_owned()),
            "coherent-act" => Some(cell.id.clone()),
            id => id
                .strip_prefix("toolkit-")
                .and_then(|name| name.strip_suffix("-journey"))
                .map(|name| format!("toolkits/{name}"))
                .or_else(|| id.strip_prefix("legacy-").map(legacy_evidence_directory)),
        };
        if let Some(directory) = directory {
            let mut replies = Vec::new();
            retained_replies(root, Path::new(&directory), &mut replies)?;
            replies.sort();
            replies.retain(|reply| !cell.evidence.contains(reply));
            cell.evidence.extend(replies);
        }
    }
    Ok(())
}

fn retained_replies(
    root: &Path,
    directory: &Path,
    replies: &mut Vec<String>,
) -> Result<(), Box<dyn std::error::Error>> {
    let entries = match fs::read_dir(root.join(directory)) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let relative = directory.join(&name);
        let kind = entry.file_type()?;
        if kind.is_dir() {
            retained_replies(root, &relative, replies)?;
        } else if kind.is_file()
            && name.to_str().is_some_and(|name| {
                name.ends_with("-response.json")
                    || name == outside_in::POST_STOP_HEALTH_REPLY
                    || name == outside_in::CAPABILITY_SNAPSHOT
            })
        {
            replies.push(path_text(&relative)?.to_owned());
        }
    }
    Ok(())
}

fn verify_evidence_pointers(
    root: &Path,
    cells: &[CampaignCell],
) -> Result<(), Box<dyn std::error::Error>> {
    for pointer in cells.iter().flat_map(|cell| &cell.evidence) {
        let relative = Path::new(pointer);
        if relative.is_absolute()
            || relative
                .components()
                .any(|component| !matches!(component, std::path::Component::Normal(_)))
        {
            return Err(format!(
                "campaign evidence pointer is not a safe relative path: {pointer}"
            )
            .into());
        }
        let path = root.join(relative);
        let metadata = path.symlink_metadata().map_err(|error| {
            format!(
                "campaign evidence pointer {} is missing: {error}",
                path.display()
            )
        })?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(format!(
                "campaign evidence pointer {} is not a regular file",
                path.display()
            )
            .into());
        }
    }
    Ok(())
}

fn totals(record: &FinalCampaignRecord) -> CoverageTotals {
    let mut totals = BTreeMap::new();
    for cell in &record.cells {
        *totals.entry(format!("{:?}", cell.outcome)).or_insert(0) += 1;
    }
    CoverageTotals {
        passed: *totals.get("Passed").unwrap_or(&0),
        failed: *totals.get("Failed").unwrap_or(&0),
        inconclusive: *totals.get("Inconclusive").unwrap_or(&0),
        unavailable: *totals.get("Unavailable").unwrap_or(&0),
    }
}

fn generated_at() -> Result<String, Box<dyn std::error::Error>> {
    let seconds = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    Ok(format!("unix:{seconds}"))
}

fn path_text(path: &Path) -> Result<&str, Box<dyn std::error::Error>> {
    path.to_str()
        .ok_or_else(|| format!("non-UTF-8 path: {}", path.display()).into())
}

fn wait_command() -> Command {
    // A newline arms the delay. EOF alone cancels it when preparation or
    // dispatch fails. exec preserves the PID cited by the Wait.
    let mut command = Command::new("sh");
    command
        .args(["-c", "if IFS= read -r trigger; then exec sleep 2; fi"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

#[cfg(test)]
#[path = "tests/wait_process.rs"]
mod wait_process;

#[cfg(test)]
mod corpus_tests {
    use super::*;

    #[test]
    fn supplied_corpus_requires_the_settled_documents_and_coherent_action_order() {
        let shipped = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("corpus")
            .join(saved_corpus_directory_name());
        let corpus = PrivateRoot::create_scratch("campaign-corpus").unwrap();
        for entry in fs::read_dir(shipped).unwrap() {
            let entry = entry.unwrap();
            fs::copy(entry.path(), corpus.path().join(entry.file_name())).unwrap();
        }
        let (identity, template) = load_saved_corpus(corpus.path()).unwrap();
        let mut observation =
            ToolObservation::of_image(image::RgbaImage::new(1, 1), (0.0, 0.0), (1.0, 1.0));
        observation.id = 74;
        observation.source = json!({"type": "output", "output_id": "TEST"});
        let targets = LogicalTargets {
            centre: (21.0, 22.0),
            boundary_a: (11.0, 12.0),
            boundary_b: (13.0, 14.0),
            entry: (51.0, 52.0),
            drag_from: (31.0, 32.0),
            drag_to: (41.0, 42.0),
            surface_origin: (0.0, 0.0),
            surface_scale: (1.0, 1.0),
        };
        let request =
            serde_json::to_value(template.request(&observation, targets, 1234).unwrap()).unwrap();
        assert_eq!(request["observation_id"], json!(74));
        assert_eq!(request["actions"][0]["from"], json!({"x": 31.0, "y": 32.0}));
        assert_eq!(request["actions"][0]["to"], json!({"x": 41.0, "y": 42.0}));
        assert_eq!(
            request["actions"][1]["position"],
            json!({"x": 51.0, "y": 52.0})
        );
        assert_eq!(
            request["actions"][2]["position"],
            json!({"x": 11.0, "y": 12.0})
        );
        assert_eq!(request["actions"][4]["predicate"]["pid"], json!(1234));
        assert_eq!(request["actions"][5]["source"], observation.source);
        assert_eq!(identity.documents.len(), CORPUS_ACT_DOCUMENTS.len() + 1);
        let manifest_path = corpus.path().join("manifest.json");
        let manifest: Value = serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
        let check = |document: &str, content: &Value, reason: &str| {
            corpus.write_json(document, content).unwrap();
            let error = load_saved_corpus(corpus.path())
                .err()
                .expect("accepted invalid corpus");
            assert!(error.to_string().contains(reason), "{error}");
        };

        let mut invalid = manifest.clone();
        invalid["schema_major"] = json!(waldo_protocol::SCHEMA_MAJOR_VERSION + 1);
        check("manifest.json", &invalid, "not the settled");
        let mut invalid = manifest.clone();
        invalid["documents"].as_array_mut().unwrap().pop();
        check("manifest.json", &invalid, "is missing requests");
        let mut invalid = manifest.clone();
        invalid["documents"][1] = invalid["documents"][0].clone();
        check("manifest.json", &invalid, "duplicate saved request");
        let mut invalid = manifest.clone();
        invalid["documents"][0]["file"] = "../pointer.json".into();
        check("manifest.json", &invalid, "invalid file name");
        corpus.write_json("manifest.json", &manifest).unwrap();

        let observe = corpus.path().join("observe.json");
        let original = fs::read(&observe).unwrap();
        check(
            "observe.json",
            &json!({"source": {"type": "bad-source"}}),
            "invalid saved request",
        );
        fs::remove_file(&observe).unwrap();
        let target = corpus.path().join("external-observe.json");
        fs::write(&target, &original).unwrap();
        std::os::unix::fs::symlink(&target, &observe).unwrap();
        let error = load_saved_corpus(corpus.path()).err().unwrap();
        assert!(
            error
                .to_string()
                .contains("observe.json is not a regular file"),
            "{error}"
        );
        fs::remove_file(&observe).unwrap();
        fs::write(&observe, original).unwrap();

        let template_path = corpus.path().join("coherent-act.json");
        let template: Value = serde_json::from_slice(&fs::read(&template_path).unwrap()).unwrap();
        let mut invalid = template.clone();
        invalid["actions"].as_array_mut().unwrap().pop();
        check(
            "coherent-act.json",
            &invalid,
            "must contain drag, click, move",
        );
        let mut invalid = template;
        invalid["actions"][4]["predicate"] = json!({"type": "frame_changed", "from": 0});
        check("coherent-act.json", &invalid, "process-exit wait");
        check(
            "coherent-act.json",
            &json!({"actions": []}),
            "invalid saved request",
        );
    }
}

#[cfg(test)]
mod targeting_tests {
    use image::{Rgba, RgbaImage};

    use waldo_verification::{
        CONFORMANCE_SCHEMA_VERSION, CampaignOutcome, DisplayRoute, FixtureEvent,
        FixtureTargetGeometry, FixtureTargetRect, FixtureToolkit, PrivateRoot,
    };

    use super::{
        CoherentActEvidence, FixtureSegmentEvidence, FocusMoves, FocusReading,
        coherent_act_candidate, coherent_act_shortfall, explicit_keys_seen, finish_coverage,
        journey_shortfall, record_coherent_act, standalone_move_seen, surface_region, targets,
        verify_evidence_pointers,
    };
    use crate::{outside_in::ToolObservation, scripted_peer::Shortfall};

    fn rect(x: f64, y: f64, width: f64, height: f64) -> FixtureTargetRect {
        FixtureTargetRect {
            x,
            y,
            width,
            height,
        }
    }

    /// A 300 by 200 model image of a window at (1000, 500) on the desktop,
    /// two logical pixels to each model pixel, with seed 0's surface colour
    /// painted over model columns 50 to 249 and rows 20 to 119.
    fn observed_window() -> ToolObservation {
        let mut image = RgbaImage::new(300, 200);
        for x in 50..250 {
            for y in 20..120 {
                image.put_pixel(x, y, Rgba([32, 32, 32, 255]));
            }
        }
        ToolObservation::of_image(image, (1000.0, 500.0), (600.0, 400.0))
    }

    fn event(kind: &str, control: &str, x: Option<f64>, y: Option<f64>) -> FixtureEvent {
        FixtureEvent {
            schema_version: CONFORMANCE_SCHEMA_VERSION,
            fixture_version: "test".to_owned(),
            toolkit: FixtureToolkit::Gtk,
            display_route: DisplayRoute::NativeWayland,
            seed: 0,
            sequence: 0,
            recorded_at_unix_ns: 0,
            kind: kind.to_owned(),
            control: control.to_owned(),
            x,
            y,
            button: None,
            horizontal_delta: None,
            vertical_delta: None,
            physical_key: None,
            logical_key_sha256: None,
            modifiers: Vec::new(),
            text_length: None,
            text_sha256: None,
        }
    }

    #[test]
    fn the_entry_is_placed_from_the_observed_surface_at_the_fixture_s_scale() {
        let observation = observed_window();
        let region = surface_region(&observation, 0).unwrap();
        // The fixture publishes a 200 by 100 surface that the desktop shows
        // 400 by 200 logical pixels wide, so its entry, 25 of its pixels
        // below the surface, lies 50 logical pixels below it.
        let geometry = FixtureTargetGeometry {
            surface: rect(10.0, 10.0, 200.0, 100.0),
            entry: rect(10.0, 120.0, 200.0, 30.0),
        };

        let planned = targets(&observation, region, &geometry).unwrap();

        assert_eq!(region, (50, 20, 249, 119));
        assert_eq!(planned.entry, (1298.0, 790.0));
        assert_eq!(planned.centre, (1298.0, 638.0));
    }

    #[test]
    fn only_a_surface_position_at_the_target_after_the_entry_click_proves_the_move() {
        let observation = observed_window();
        let region = surface_region(&observation, 0).unwrap();
        let geometry = FixtureTargetGeometry {
            surface: rect(10.0, 10.0, 200.0, 100.0),
            entry: rect(10.0, 120.0, 200.0, 30.0),
        };
        let planned = targets(&observation, region, &geometry).unwrap();
        let surface = "interaction-surface";
        let mut journal = vec![
            event("pointer_pressed", surface, Some(66.0), Some(49.0)),
            event("pointer_moved", surface, Some(5.0), Some(5.0)),
            event("pointer_pressed", "text-entry", None, None),
            event("pointer_entered", surface, Some(70.0), Some(50.0)),
        ];
        assert!(!standalone_move_seen(&journal, planned));

        journal.push(event("pointer_entered", surface, Some(5.0), Some(5.0)));
        assert!(standalone_move_seen(&journal, planned));

        journal.last_mut().unwrap().kind = "pointer_moved".to_owned();
        assert!(standalone_move_seen(&journal, planned));

        // Missing either axis is enough to reject a move.
        journal.last_mut().unwrap().x = Some(10.0);
        assert!(!standalone_move_seen(&journal, planned));
        journal.last_mut().unwrap().x = Some(5.0);
        journal.last_mut().unwrap().y = Some(10.0);
        assert!(!standalone_move_seen(&journal, planned));

        journal.last_mut().unwrap().y = Some(5.0);
        assert!(standalone_move_seen(&journal, planned));
        // The target crossing remains in the journal when the pointer ends elsewhere.
        journal.push(event("pointer_moved", surface, Some(10.0), Some(5.0)));
        assert!(!standalone_move_seen(&journal, planned));
        journal.pop();
        journal.push(event("pointer_left", surface, None, None));
        assert!(!standalone_move_seen(&journal, planned));
        journal.pop();

        // A displaced drag fails even though the final move is in place.
        journal[0].y = Some(54.0);
        assert!(!standalone_move_seen(&journal, planned));
    }

    #[test]
    fn the_relative_move_and_the_path_are_each_shown_by_where_the_pointer_was() {
        let observation = observed_window();
        let region = surface_region(&observation, 0).unwrap();
        let geometry = FixtureTargetGeometry {
            surface: rect(10.0, 10.0, 200.0, 100.0),
            entry: rect(10.0, 120.0, 200.0, 30.0),
        };
        let planned = targets(&observation, region, &geometry).unwrap();
        let surface = "interaction-surface";
        let at = |kind: &str, point: (f64, f64)| {
            let (x, y) = super::surface_position(point, planned);
            event(kind, surface, Some(x), Some(y))
        };
        let corner = planned.boundary_b;
        let landing = (
            corner.0 + super::RELATIVE_MOVE.0,
            corner.1 + super::RELATIVE_MOVE.1,
        );
        assert!(super::relative_move_seen(
            &[at("pointer_moved", corner), at("pointer_pressed", landing)],
            planned
        ));
        // Without the relative move the press lands on the corner.
        assert!(!super::relative_move_seen(
            &[at("pointer_moved", landing), at("pointer_pressed", corner)],
            planned
        ));

        let part_way = |share: f64| {
            (
                planned.drag_to.0 + share * (planned.centre.0 - planned.drag_to.0),
                planned.drag_to.1 + share * (planned.centre.1 - planned.drag_to.1),
            )
        };
        let released = at("pointer_released", planned.drag_to);
        for (point, shown) in [
            (part_way(0.8), true),
            (part_way(1.0), true),
            (part_way(0.1), false),
            (planned.drag_from, false),
            (corner, false),
        ] {
            let journal = [released.clone(), at("pointer_moved", point)];
            assert_eq!(
                super::pointer_path_seen(&journal, planned),
                shown,
                "{point:?}"
            );
        }
        // The same move before the drag's end is another action's.
        assert!(!super::pointer_path_seen(
            &[at("pointer_moved", part_way(0.8)), released],
            planned
        ));
    }

    /// The surface's part of a journey's journal: three clicks of the primary
    /// button, with the entry's own click after them.
    fn surface_journal() -> Vec<FixtureEvent> {
        let mut journal = Vec::new();
        for _ in 0..3 {
            for kind in ["pointer_pressed", "pointer_released"] {
                let mut surface = event(kind, "interaction-surface", None, None);
                surface.button = Some(1);
                journal.push(surface);
            }
        }
        for kind in ["pointer_pressed", "pointer_released"] {
            journal.push(event(kind, "text-entry", None, None));
        }
        journal
    }

    #[test]
    fn the_surface_must_show_three_primary_clicks_in_order_and_nothing_else() {
        let journal = surface_journal();
        assert!(super::surface_buttons_seen(&journal));

        for index in 0..6 {
            let mut missing = journal.clone();
            missing.remove(index);
            assert!(!super::surface_buttons_seen(&missing), "without {index}");
            let mut other_button = journal.clone();
            other_button[index].button = Some(3);
            assert!(!super::surface_buttons_seen(&other_button), "{index}");
        }
        let mut out_of_order = journal.clone();
        out_of_order.swap(1, 2);
        assert!(!super::surface_buttons_seen(&out_of_order));
        let mut repeated = journal.clone();
        repeated.push(journal[0].clone());
        assert!(!super::surface_buttons_seen(&repeated));
    }

    fn focus_moves() -> FocusMoves {
        FocusMoves {
            home_workspace: 10,
            workspace: FocusReading {
                before: Some(10),
                after: Some(11),
                target: 11,
            },
            window: FocusReading {
                before: None,
                after: Some(2),
                target: 2,
            },
            window_workspace_after: Some(10),
            focused_workspace_after: Some(10),
        }
    }

    fn complete_segment() -> FixtureSegmentEvidence {
        let state = serde_json::from_value(serde_json::json!({
            "descriptor": {
                "schema_version": CONFORMANCE_SCHEMA_VERSION, "fixture_version": "test",
                "toolkit": "gtk", "display_route": "native_wayland", "seed": 1, "title": "test",
                "capabilities": {
                    "pointer": true, "keyboard": true, "text": true, "scroll": true,
                    "drag": true, "delayed_state": true, "final_consumer_log": true
                }
            },
            "runtime_backend": "test", "recorded_at_unix_ns": 0, "sequence": 16, "ready": true,
            "phase": "ready", "focused_control": null, "text_length": 4, "text_sha256": null,
            "selection": null, "target_geometry": null, "counters": {
                "pointer_moves": 4, "pointer_presses": 3, "pointer_releases": 3, "clicks": 2,
                "entry_clicks": 1, "drags": 1, "horizontal_scrolls": 1, "vertical_scrolls": 1,
                "key_presses": 3, "key_releases": 3, "text_changes": 1, "delayed_completions": 0
            }
        }))
        .unwrap();
        FixtureSegmentEvidence {
            state,
            explicit_keys_seen: true,
            surface_buttons_seen: true,
            relative_move_seen: true,
            pointer_path_seen: true,
            event_count: 16,
            receipts_complete: true,
            focus: Some(focus_moves()),
            text_held: true,
            trouble: Vec::new(),
        }
    }

    #[test]
    fn a_journey_that_falls_short_names_everything_it_lacked() {
        let [gtk, _, electron, _] = crate::toolkit_fixtures::SPECS;
        assert_eq!(journey_shortfall(gtk, &complete_segment()), None);

        let failing: &[Shortfall<FixtureSegmentEvidence>] = &[
            (
                |segment| segment.state.counters.pointer_moves = 3,
                "pointer moves",
            ),
            (|segment| segment.surface_buttons_seen = false, "presses"),
            (|segment| segment.relative_move_seen = false, "relative"),
            (|segment| segment.pointer_path_seen = false, "path"),
            (|segment| segment.state.counters.clicks = 1, "two clicks"),
            (
                |segment| segment.state.counters.entry_clicks = 0,
                "text entry",
            ),
            (|segment| segment.state.counters.drags = 0, "a drag"),
            (
                |segment| segment.state.counters.horizontal_scrolls = 0,
                "scroll",
            ),
            (|segment| segment.explicit_keys_seen = false, "chord"),
            (|segment| segment.text_held = false, "typed text"),
            (|segment| segment.event_count = 15, "sixteen"),
            (|segment| segment.receipts_complete = false, "receipt"),
            (
                |segment| segment.focus.as_mut().unwrap().window.after = Some(3),
                "focus moving to the fixture's window",
            ),
            (|segment| segment.focus = None, "where focus went"),
        ];
        for &(fail, expected) in failing {
            let mut segment = complete_segment();
            fail(&mut segment);
            let reason = journey_shortfall(gtk, &segment).unwrap();
            assert!(reason.contains(expected), "{reason}");
        }

        let mut unscrolled = complete_segment();
        unscrolled.state.counters.vertical_scrolls = 0;
        assert_eq!(journey_shortfall(electron, &unscrolled), None);
        unscrolled.explicit_keys_seen = false;
        let reason = journey_shortfall(gtk, &unscrolled).unwrap();
        assert!(
            reason.contains("a scroll each way; the explicit key press"),
            "{reason}"
        );
    }

    #[test]
    fn focus_must_leave_for_the_other_workspace_and_come_back_with_the_window_in_place() {
        assert!(focus_moves().shortfall().is_empty());
        for (before, after) in [
            (Some(11), Some(11)),
            (Some(10), Some(10)),
            (Some(10), Some(12)),
            (Some(10), None),
        ] {
            let mut moves = focus_moves();
            moves.workspace.before = before;
            moves.workspace.after = after;
            assert_eq!(moves.shortfall().len(), 1, "{before:?} to {after:?}");
        }
        // Bringing the window to the other workspace focuses it there, with
        // the first workspace never focused again.
        let mut brought = focus_moves();
        brought.window_workspace_after = Some(11);
        brought.focused_workspace_after = Some(11);
        let missing = brought.shortfall();
        assert_eq!(missing.len(), 1);
        assert!(
            missing[0].contains("returning to workspace 10"),
            "{missing:?}"
        );
        let mut elsewhere = focus_moves();
        elsewhere.focused_workspace_after = Some(11);
        assert_eq!(elsewhere.shortfall().len(), 1);
    }

    #[test]
    fn the_other_workspace_is_on_the_fixtures_output_wherever_focus_is() {
        let workspace = |id, output: &str, is_focused| niri_ipc::Workspace {
            id,
            idx: 1,
            name: None,
            output: Some(output.to_owned()),
            is_urgent: false,
            is_active: is_focused,
            is_focused,
            active_window_id: None,
        };
        let workspaces = [
            workspace(1, "OTHER", true),
            workspace(2, "OTHER", false),
            workspace(3, "FIXTURE", false),
            workspace(4, "FIXTURE", false),
        ];
        assert_eq!(
            super::other_workspace(&workspaces, 3).unwrap(),
            ("FIXTURE".to_owned(), 4)
        );
        let error = super::other_workspace(&workspaces[..3], 3).unwrap_err();
        assert!(error.to_string().contains("on FIXTURE"), "{error}");
        assert!(super::other_workspace(&workspaces, 9).is_err());
    }

    #[test]
    fn a_failed_clean_up_is_told_beside_everything_a_journey_lacked() {
        let [gtk, ..] = crate::toolkit_fixtures::SPECS;
        let still_running = || Err(std::io::Error::other("still running"));
        let mut segment = complete_segment();
        segment.relative_move_seen = false;
        let mut removed = true;
        let ended = super::end_fixture(Ok(segment), "ending it", still_running, &mut removed);
        assert_eq!(
            journey_shortfall(gtk, &ended.unwrap()).unwrap(),
            "ending it failed: still running; the journey did not show: the relative pointer \
             move, by where the first press landed"
        );
        assert!(!removed);

        // A clean-up that failed after a whole journey fails it too.
        let ended = super::end_fixture(
            Ok(complete_segment()),
            "ending it",
            still_running,
            &mut true,
        );
        assert_eq!(
            journey_shortfall(gtk, &ended.unwrap()).unwrap(),
            "ending it failed: still running"
        );

        let error = super::end_fixture::<FixtureSegmentEvidence>(
            Err("the journey failed".into()),
            "ending it",
            still_running,
            &mut true,
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "the journey failed; ending it also failed: still running"
        );
        // One confirmed end does not undo an earlier unconfirmed one.
        let mut removed = false;
        super::end_fixture(Ok(complete_segment()), "ending it", || Ok(()), &mut removed).unwrap();
        assert!(!removed);
    }

    #[test]
    fn a_coherent_act_that_stopped_at_its_wait_names_the_wait_and_what_was_missing() {
        let root = PrivateRoot::create_scratch("coherent-stopped").unwrap();
        let mut act = complete_coherent_act();
        act.saved_document = "saved.json".to_owned();
        act.wait_process_exited = false;
        act.fixture_process_removed = false;
        act.trouble = vec!["action 5 (wait) was failed".to_owned()];
        let mut cell = coherent_act_candidate(None);
        cell.reason = None;
        let (cell, _) = record_coherent_act(cell, &root, None, Ok(act));
        assert_eq!(cell.outcome, CampaignOutcome::Failed);
        assert_eq!(
            cell.reason.unwrap(),
            "action 5 (wait) was failed; the coherent Act did not show: the awaited process \
             ending during the Act; the fixture's process removed"
        );
    }

    #[test]
    fn the_private_text_counts_as_typed_wherever_the_journey_failed() {
        let root = PrivateRoot::create_scratch("text-held").unwrap();
        let mut state = complete_segment().state;
        state.text_sha256 = Some("digest".to_owned());
        let path = root.write_json("state.json", &state).unwrap();
        assert!(super::text_held(&path, "digest"));
        assert!(!super::text_held(&path, "another"));
        assert!(!super::text_held(
            &root.path().join("absent.json"),
            "digest"
        ));
    }

    #[test]
    fn the_saved_request_does_not_hold_the_private_text() {
        let marker = super::private_marker(7);
        let request = serde_json::json!({"actions": [{"type": "text", "text": marker}]});
        let kept = super::without_payloads(&request, &super::marker_payload(&marker));
        assert_eq!(
            kept["actions"][0]["text"],
            "<redacted:final-private-marker>"
        );
        assert_eq!(request["actions"][0]["text"], marker);
    }

    #[test]
    fn a_pointer_move_that_reaches_the_journal_late_is_waited_for() {
        use std::{io::Write, time::Duration};

        let root = PrivateRoot::create_scratch("late-move").unwrap();
        let path = root.path().join("events.jsonl");
        let observation = observed_window();
        let region = surface_region(&observation, 0).unwrap();
        let geometry = FixtureTargetGeometry {
            surface: rect(10.0, 10.0, 200.0, 100.0),
            entry: rect(10.0, 120.0, 200.0, 30.0),
        };
        let planned = targets(&observation, region, &geometry).unwrap();
        let surface = "interaction-surface";
        let line = |sequence, mut event: FixtureEvent| {
            event.sequence = sequence;
            serde_json::to_string(&event).unwrap() + "\n"
        };
        let early = [
            line(1, event("pointer_entered", surface, Some(5.0), Some(5.0))),
            line(2, event("pointer_pressed", surface, Some(66.0), Some(49.0))),
            line(3, event("pointer_pressed", "text-entry", None, None)),
        ]
        .concat();
        std::fs::write(&path, &early).unwrap();

        // The event before the Act does not count.
        let (events, seen) =
            super::wait_for_standalone_move(&path, 1, planned, Duration::ZERO).unwrap();
        assert_eq!((events.len(), seen), (2, false));

        let late = line(4, event("pointer_moved", surface, Some(5.0), Some(5.0)));
        let writer_path = path.clone();
        let writer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            std::fs::OpenOptions::new()
                .append(true)
                .open(writer_path)
                .unwrap()
                .write_all(late.as_bytes())
                .unwrap();
        });
        let (events, seen) =
            super::wait_for_standalone_move(&path, 1, planned, Duration::from_secs(20)).unwrap();
        writer.join().unwrap();
        assert_eq!((events.len(), seen), (3, true));
        assert!(super::wait_for_standalone_move(&path, 9, planned, Duration::ZERO).is_err());
    }

    #[test]
    fn text_events_cannot_replace_any_explicit_key_transition() {
        let key = |kind, name: &str, modifiers: &[&str]| {
            let mut event = event(kind, "text-entry", None, None);
            event.logical_key_sha256 = Some(crate::digest::sha256_bytes(name.as_bytes()).unwrap());
            event.modifiers = modifiers
                .iter()
                .map(|modifier| (*modifier).to_owned())
                .collect();
            event
        };
        let keys = vec![
            key("key_pressed", "a", &[]),
            key("key_released", "a", &[]),
            key("key_pressed", "F6", &[]),
            key("key_released", "F6", &[]),
            key("key_pressed", "Control_L", &[]),
            key("key_pressed", "F7", &["control"]),
            key("key_released", "F7", &["control"]),
            key("key_released", "Control_L", &["control"]),
        ];
        assert!(explicit_keys_seen(&keys).unwrap());
        for index in 2..keys.len() {
            let mut missing = keys.clone();
            missing.remove(index);
            assert!(
                !explicit_keys_seen(&missing).unwrap(),
                "accepted without transition {index}"
            );
        }
        let mut no_control = keys;
        no_control[5].modifiers.clear();
        assert!(!explicit_keys_seen(&no_control).unwrap());
    }

    #[test]
    fn coherent_act_requires_an_admitted_gtk_fixture() {
        let cell = coherent_act_candidate(None);
        assert_eq!(
            cell.outcome,
            waldo_verification::CampaignOutcome::Unavailable
        );
        assert_eq!(cell.evidence, ["admission/toolkits/gtk/result.json"]);
        assert!(cell.reason.is_some());
    }

    fn complete_coherent_act() -> CoherentActEvidence {
        CoherentActEvidence {
            saved_document: String::new(),
            saved_document_sha256: String::new(),
            pointer_move_distinctive: true,
            drag_distinctive: true,
            click_distinctive: true,
            text_distinctive: true,
            wait_process_exited: true,
            capture_returned: true,
            screenshot_changed: true,
            ordered_receipts: true,
            application_event_count: 10,
            final_image_sha256: Some(String::new()),
            fixture_process_removed: true,
            trouble: Vec::new(),
        }
    }

    #[test]
    fn the_wait_receipt_requires_the_process_to_be_reaped_during_the_act() {
        use std::time::{Duration, Instant};

        let now = Instant::now();
        let at = |ms| now + Duration::from_millis(ms);
        let response = serde_json::json!({"result": {"structuredContent": {"result": {
            "receipts": [{}, {}, {}, {}, {"predicate_result": true}]
        }}}});
        assert!(!super::confirmed_exit(
            &response,
            at(10),
            Some(at(30)),
            at(20)
        ));
        assert!(!super::confirmed_exit(
            &response,
            at(10),
            Some(at(5)),
            at(20)
        ));
        assert!(super::confirmed_exit(
            &response,
            at(10),
            Some(at(15)),
            at(20)
        ));
        assert!(!super::confirmed_exit(
            &serde_json::Value::Null,
            at(10),
            Some(at(15)),
            at(20)
        ));
    }

    #[test]
    fn a_process_is_timed_as_it_ends_and_not_as_it_is_asked_after() {
        use std::time::{Duration, Instant};

        let process = crate::owned_process::ChildGuard::spawn(
            std::process::Command::new("sh").args(["-c", "exit 0"]),
        )
        .unwrap();
        let reaper = super::reap_in_background(process);
        std::thread::sleep(Duration::from_millis(500));
        let asked_at = Instant::now();
        let (status, reaped_at) = reaper.join().unwrap().unwrap();
        assert!(status.success());
        assert!(reaped_at < asked_at);
    }

    #[test]
    fn a_failed_cell_links_the_replies_in_its_own_directory() {
        let root = PrivateRoot::create_scratch("failed-cell-replies").unwrap();
        let reply = "toolkits/gtk/act-response.json";
        root.write_json(reply, &serde_json::json!({})).unwrap();
        root.write_json("toolkits/gtk/request.json", &serde_json::json!({}))
            .unwrap();
        root.write_json("toolkits/qt/act-response.json", &serde_json::json!({}))
            .unwrap();
        let mut cell = super::toolkit_journey_cell(crate::toolkit_fixtures::SPECS[0], None);
        assert_eq!(cell.id, "toolkit-gtk-journey");
        cell.outcome = CampaignOutcome::Failed;
        cell.evidence.clear();
        let mut coherent = coherent_act_candidate(None);
        coherent.outcome = CampaignOutcome::Failed;
        coherent.evidence.clear();
        let coherent_reply = "coherent-act/initial-observe-response.json";
        root.write_json(coherent_reply, &serde_json::json!({}))
            .unwrap();

        // Without its links neither cell has evidence, and is refused.
        let coverage = finish(root.path(), vec![cell, coherent]);

        assert_eq!(coverage.cells[0].evidence, [reply]);
        assert_eq!(coverage.cells[1].evidence, [coherent_reply]);
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(root.path().join("coverage.json")).unwrap())
                .unwrap();
        assert_eq!(saved["cells"][0]["evidence"][0], reply);
        assert_eq!(saved["cells"][1]["evidence"][0], coherent_reply);
    }

    fn finish(
        root: &std::path::Path,
        cells: Vec<waldo_verification::CampaignCell>,
    ) -> waldo_verification::FinalCampaignRecord {
        finish_coverage(root, cells, waldo_protocol::SCHEMA_MAJOR_VERSION).unwrap()
    }

    #[test]
    fn a_failed_legacy_cell_links_its_nested_replies() {
        let root = PrivateRoot::create_scratch("legacy-cell-replies").unwrap();
        let failure = "failures/legacy-coordinate-completion.json";
        let act = "legacy/coordinate-completion/delayed/act-response.json";
        let observe = "legacy/coordinate-completion/delayed/observe-response.json";
        let health = "legacy/coordinate-completion/transparent-interception/post-stop-health.json";
        let query = "legacy/coordinate-completion/capability-snapshot.json";
        for path in [
            failure,
            act,
            observe,
            health,
            query,
            "legacy/coordinate-completion/delayed/observe-request.json",
            "legacy/accessibility/accessibility/invoke-response.json",
        ] {
            root.write_json(path, &serde_json::json!({})).unwrap();
        }
        let mut cell = super::coherent_act_candidate(None);
        cell.id = "legacy-coordinate-completion".to_owned();
        cell.outcome = CampaignOutcome::Failed;
        cell.evidence = vec![failure.to_owned()];

        let coverage = finish(root.path(), vec![cell]);
        assert_eq!(
            coverage.cells[0].evidence,
            [failure, query, act, observe, health]
        );
    }

    #[test]
    fn each_thing_the_coherent_act_lacks_fails_it_by_name() {
        assert!(coherent_act_shortfall(&complete_coherent_act()).is_empty());
        let failing: &[Shortfall<CoherentActEvidence>] = &[
            (|act| act.pointer_move_distinctive = false, "pointer move"),
            (|act| act.drag_distinctive = false, "drag"),
            (|act| act.click_distinctive = false, "click"),
            (|act| act.text_distinctive = false, "text"),
            (|act| act.wait_process_exited = false, "awaited process"),
            (|act| act.capture_returned = false, "capture"),
            (|act| act.screenshot_changed = false, "screenshot"),
            (|act| act.ordered_receipts = false, "receipt"),
            (|act| act.fixture_process_removed = false, "removed"),
        ];
        for &(fail, expected) in failing {
            let mut evidence = complete_coherent_act();
            fail(&mut evidence);
            let missing = coherent_act_shortfall(&evidence);
            assert_eq!(missing.len(), 1);
            assert!(missing[0].contains(expected), "{missing:?}");
        }
    }

    #[test]
    fn coherent_act_records_setup_and_result_write_failures_as_failed_cells() {
        let root = PrivateRoot::create_scratch("coherent-record-test").unwrap();
        let setup = || {
            let mut cell = coherent_act_candidate(None);
            cell.reason = None;
            cell.evidence.clear();
            cell
        };
        let (cell, result) = record_coherent_act(
            setup(),
            &root,
            None,
            Err("could not prepare control.json".into()),
        );
        assert_eq!(cell.outcome, CampaignOutcome::Failed);
        assert!(result.is_none());
        assert!(cell.reason.as_deref().unwrap().contains("control.json"));
        verify_evidence_pointers(root.path(), &[cell]).unwrap();

        root.create_directory("coherent-act/result.json").unwrap();
        let paths = super::fixture_paths(&root, "coherent", "gtk").unwrap();
        root.write_json(
            "coherent-act/final-state.json",
            &serde_json::json!({"ready": true}),
        )
        .unwrap();
        let (cell, result) =
            record_coherent_act(setup(), &root, Some(&paths), Ok(complete_coherent_act()));
        assert_eq!(cell.outcome, CampaignOutcome::Failed);
        assert!(result.is_none());
        assert!(cell.reason.as_deref().unwrap().contains("result.json"));
        assert!(
            cell.evidence
                .iter()
                .any(|path| path == "coherent-act/final-state.json")
        );
        verify_evidence_pointers(root.path(), &[cell]).unwrap();
    }

    #[test]
    fn an_entry_beyond_the_observed_window_is_refused() {
        let observation = observed_window();
        let region = surface_region(&observation, 0).unwrap();
        let geometry = FixtureTargetGeometry {
            surface: rect(0.0, 0.0, 200.0, 100.0),
            entry: rect(0.0, 200.0, 200.0, 30.0),
        };

        assert!(targets(&observation, region, &geometry).is_err());
    }
}

#[cfg(test)]
mod receipt_tests {
    use serde_json::json;

    use super::receipts_executed_in_order;

    fn act(receipts: serde_json::Value) -> serde_json::Value {
        json!({"result": {"structuredContent": {"result": {"receipts": receipts}}}})
    }

    #[test]
    fn receipts_must_cover_every_action_once_in_order() {
        let executed = |index: usize| json!({"index": index, "status": "executed"});

        assert!(receipts_executed_in_order(
            &act(json!([executed(0), executed(1)])),
            2
        ));
        assert!(!receipts_executed_in_order(&act(json!([executed(0)])), 2));
        assert!(!receipts_executed_in_order(
            &act(json!([executed(1), executed(0)])),
            2
        ));
        assert!(!receipts_executed_in_order(
            &act(json!([executed(0), executed(0)])),
            2
        ));
        assert!(!receipts_executed_in_order(
            &act(json!([executed(0), {"index": 1, "status": "failed"}])),
            2
        ));
    }
}

#[cfg(test)]
mod verdict_tests {
    use waldo_verification::{
        CONFORMANCE_SCHEMA_VERSION, CampaignCell, CampaignOutcome, EvidenceMaturity,
        FinalCampaignRecord, PrivacyScan,
    };

    use super::{FinalCampaignSummary, cell_toolkit, totals, verdict};
    use crate::{mixed_application::MixedApplicationTask, scripted_peer::Shortfall};

    fn cell(id: &str, outcome: CampaignOutcome, reason: Option<&str>) -> CampaignCell {
        CampaignCell {
            id: id.to_owned(),
            action_families: vec!["family".to_owned()],
            outcome,
            reason: reason.map(str::to_owned),
            final_consumers: vec!["consumer".to_owned()],
            evidence: vec!["evidence.json".to_owned()],
        }
    }

    #[test]
    fn cells_are_counted_under_the_toolkit_whose_fixture_ran_them() {
        assert_eq!(cell_toolkit("environment-toolkit-xwayland"), "XWayland");
        assert_eq!(cell_toolkit("toolkit-qt-journey"), "Qt");
        assert_eq!(cell_toolkit("legacy-clipboard"), "GTK");
        assert_eq!(cell_toolkit("coherent-act"), "GTK");
        assert_eq!(cell_toolkit("environment-scale-2.0"), "Desktop");
        assert_eq!(cell_toolkit("cli-binary"), "Desktop");
    }

    #[test]
    fn the_verdict_names_the_mixed_task_and_every_cell_that_did_not_pass() {
        let record = FinalCampaignRecord {
            schema_version: CONFORMANCE_SCHEMA_VERSION,
            evidence_maturity: EvidenceMaturity::Final,
            binding_shapes_settled: true,
            corpus_schema_major: waldo_protocol::SCHEMA_MAJOR_VERSION,
            generated_at: "unix:0".to_owned(),
            cells: vec![
                cell("toolkit-gtk-journey", CampaignOutcome::Passed, None),
                cell(
                    "toolkit-qt-journey",
                    CampaignOutcome::Failed,
                    Some("no drag"),
                ),
                cell(
                    "environment-scale-2.0",
                    CampaignOutcome::Unavailable,
                    Some("one output"),
                ),
                cell(
                    "mixed-application-task",
                    CampaignOutcome::Unavailable,
                    Some("the electron fixture cannot run: no electron"),
                ),
            ],
        };

        let text = verdict(
            &record,
            true,
            &["the checkout had uncommitted changes".to_owned()],
        );

        assert!(text.starts_with("Conformance campaign FAILED"));
        assert!(text.contains("\nGTK              1       0             0            0\n"));
        assert!(text.contains("\nQt               0       1             0            0\n"));
        assert!(text.contains("\nDesktop          0       0             0            1\n"));
        assert!(text.contains(
            "Mixed-application task: unavailable (the electron fixture cannot run: no electron)"
        ));
        assert!(text.contains("failed cells:\n  toolkit-qt-journey: no drag\n"));
        assert!(text.contains("unavailable cells:\n  environment-scale-2.0: one output\n"));
        assert!(!text.contains("  mixed-application-task:"));
        assert!(text.contains("Also failed:\n  the checkout had uncommitted changes\n"));
    }

    /// A campaign of one cell with this outcome and nothing else wrong.
    fn summary(outcome: CampaignOutcome) -> FinalCampaignSummary {
        let reason = (outcome != CampaignOutcome::Passed).then_some("no drag");
        let coverage = FinalCampaignRecord {
            schema_version: CONFORMANCE_SCHEMA_VERSION,
            evidence_maturity: EvidenceMaturity::Final,
            binding_shapes_settled: true,
            corpus_schema_major: waldo_protocol::SCHEMA_MAJOR_VERSION,
            generated_at: "unix:0".to_owned(),
            cells: vec![cell("toolkit-gtk-journey", outcome, reason)],
        };
        FinalCampaignSummary {
            evidence_maturity: EvidenceMaturity::Final,
            binding_shapes_settled: true,
            corpus_schema_major: waldo_protocol::SCHEMA_MAJOR_VERSION,
            source_commit: "commit".to_owned(),
            source_tree_clean: true,
            coverage_totals: totals(&coverage),
            coverage,
            coherent_act: None,
            mixed_application_task: MixedApplicationTask::of_outcome(outcome),
            legacy_circuits_skipped: false,
            controller_runtime_removed: true,
            controller_shutdown_error: None,
            fixture_processes_removed: true,
            preflight_cleanup_failures: Vec::new(),
            private_marker_typed: true,
            privacy_scan: PrivacyScan {
                files_scanned: 1,
                leaks: Vec::new(),
            },
            sensitive_payloads_retained: false,
            failed: false,
        }
    }

    #[test]
    fn an_error_that_ends_the_campaign_names_the_cells_that_had_failed() {
        let cells = [
            cell("cli-binary", CampaignOutcome::Passed, None),
            cell(
                "legacy-clipboard",
                CampaignOutcome::Failed,
                Some("no paste"),
            ),
            cell(
                "environment-scale",
                CampaignOutcome::Unavailable,
                Some("one output"),
            ),
        ];
        let error =
            super::with_unpassed("waldod did not start".into(), &super::failed_cells(&cells));
        assert_eq!(
            error.to_string(),
            "waldod did not start; checks not passed before that: legacy-clipboard (no paste)"
        );
    }

    #[test]
    fn a_failed_cell_or_any_other_problem_fails_the_command_and_is_told() {
        let evidence = std::path::Path::new("/evidence");
        for outcome in [CampaignOutcome::Passed, CampaignOutcome::Unavailable] {
            let settled = summary(outcome).settled();
            assert!(!settled.failed);
            assert_eq!(settled.conclusion(), Ok(()));
            let text = settled.verdict(evidence);
            assert!(text.starts_with("Conformance campaign passed"), "{text}");
            assert!(
                text.ends_with("Evidence: /evidence/summary.json\n"),
                "{text}"
            );
        }

        let failed = summary(CampaignOutcome::Failed).settled();
        assert!(failed.conclusion().is_err());
        assert!(failed.verdict(evidence).contains("no drag"));

        let failing: &[Shortfall<FinalCampaignSummary>] = &[
            (
                |summary| summary.legacy_circuits_skipped = true,
                "legacy circuits were skipped",
            ),
            (
                |summary| summary.source_tree_clean = false,
                "uncommitted changes",
            ),
            (
                |summary| summary.controller_runtime_removed = false,
                "runtime was not removed",
            ),
            (
                |summary| summary.controller_shutdown_error = Some("waldod remains".into()),
                "waldod remains",
            ),
            (
                |summary| summary.fixture_processes_removed = false,
                "process removal was not confirmed",
            ),
            (
                |summary| summary.preflight_cleanup_failures = vec!["Gtk: still running".into()],
                "Gtk: still running",
            ),
            (
                |summary| summary.sensitive_payloads_retained = true,
                "retained a private payload",
            ),
            (
                |summary| summary.private_marker_typed = false,
                "for that text shows nothing",
            ),
        ];
        for &(fail, expected) in failing {
            let mut summary = summary(CampaignOutcome::Passed);
            fail(&mut summary);
            let summary = summary.settled();
            assert!(
                summary.failed && summary.conclusion().is_err(),
                "{expected}"
            );
            let text = summary.verdict(evidence);
            assert!(text.starts_with("Conformance campaign FAILED"), "{text}");
            assert!(text.contains(expected), "{text}");
            let saved = serde_json::to_value(&summary).unwrap();
            assert_eq!(saved["failed"], true);
        }
    }

    #[test]
    fn the_summary_holds_the_mixed_task_and_the_skipped_circuits() {
        let mut summary = summary(CampaignOutcome::Failed);
        summary.legacy_circuits_skipped = true;
        let saved = serde_json::to_value(summary.settled()).unwrap();
        assert_eq!(saved["mixed_application_task"]["outcome"], "failed");
        assert_eq!(saved["legacy_circuits_skipped"], true);
    }
}
