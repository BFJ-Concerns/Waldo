use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use niri_ipc::{Request, Response, socket::Socket};
use serde::Serialize;
use serde_json::json;

use crate::{
    outside_in::after_checks,
    owned_process::{ChildGuard, process_stat},
    toolkit_fixtures::{FixtureSpec, SPECS},
};
use waldo_verification::{
    AdmissionOutcome, CONFORMANCE_SCHEMA_VERSION, DisplayRoute, EvidenceMaturity,
    FixtureDescriptor, FixtureState, FixtureToolkit, MatrixAdmissionRecord, MatrixCellAdmission,
    PrimitiveOutcome, PrivacyScan, PrivateRoot, ScenarioPrimitiveReadiness,
    ScenarioReadinessRecord, TopologySnapshot, TopologyTransform, capture_niri_topology,
    complete_fixture_events,
};

const FIXTURE_RELEASE: &str = "interaction-fixtures-v1";
const CAMPAIGN_NOT_RUN: &str =
    "fixture admission is complete, but the final action campaign has not run";
const CAMPAIGN_RECORDS_ACTIONS: &str = "this record covers fixture admission only; coverage.json \
                                        in the campaign's evidence says which actions ran";

#[derive(Clone, Debug)]
pub struct Options {
    pub evidence_directory: PathBuf,
    pub fixture_directory: PathBuf,
    pub python: PathBuf,
    pub electron: PathBuf,
    pub seed: u64,
    pub probe_only: bool,
    /// The final campaign runs this preflight and then the actions itself.
    pub within_campaign: bool,
}

impl Options {
    /// What a reader of this record alone would still be missing.
    fn finalisation_blocker(&self) -> &'static str {
        if self.within_campaign {
            CAMPAIGN_RECORDS_ACTIONS
        } else {
            CAMPAIGN_NOT_RUN
        }
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PreflightSummary {
    pub evidence_maturity: EvidenceMaturity,
    pub binding_shapes_settled: bool,
    pub fixture_release: String,
    pub matrix_admission: MatrixAdmissionRecord,
    pub scenario_readiness: ScenarioReadinessRecord,
    pub toolkits: Vec<ToolkitPreflight>,
    pub scratch_removed: bool,
    pub privacy_scan: PrivacyScan,
    pub finalisation_blockers: Vec<String>,
}

impl PreflightSummary {
    pub(crate) fn cleanup_failures(&self) -> Vec<String> {
        let mut failures = self
            .toolkits
            .iter()
            .filter(|toolkit| !toolkit.cleanup_complete)
            .map(|toolkit| {
                format!(
                    "{:?}: {}",
                    toolkit.toolkit,
                    toolkit
                        .limitation
                        .as_deref()
                        .unwrap_or("fixture cleanup was not confirmed")
                )
            })
            .collect::<Vec<_>>();
        if !self.scratch_removed {
            failures.push("preflight scratch directory was not removed".to_owned());
        }
        failures
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ToolkitPreflight {
    pub toolkit: FixtureToolkit,
    pub display_route: DisplayRoute,
    pub descriptor_valid: bool,
    pub runtime_backend: Option<String>,
    pub graphical_launch_attempted: bool,
    pub final_consumer_ready: bool,
    pub event_log_valid: bool,
    pub event_count: u64,
    pub event_log_sha256: Option<String>,
    pub compositor_window_seen: bool,
    /// Whether Niri names the fixture's own process, or one it started, as
    /// the window's client: a native Wayland client's window is its own,
    /// and an X11 window is the X11 bridge's. `None` where Niri named no
    /// process or the process's ancestry could not be read.
    pub window_owned_by_fixture: Option<bool>,
    pub x11_root_window_seen: Option<bool>,
    pub cleanup_complete: bool,
    pub limitation: Option<String>,
    pub evidence: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(deny_unknown_fields)]
struct PreflightIdentity {
    commit: String,
    working_tree_dirty: bool,
    verification_diff_sha256: String,
    files: Vec<FileIdentity>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(deny_unknown_fields)]
struct FileIdentity {
    name: String,
    path: String,
    sha256: String,
}

pub fn run(options: Options) -> Result<PreflightSummary, Box<dyn std::error::Error>> {
    let evidence = PrivateRoot::create_retained(&options.evidence_directory)?;
    let scratch = PrivateRoot::create_scratch("waldo-toolkit-preflight")?;
    let scratch_path = scratch.path().to_path_buf();
    let environment = environment_evidence();
    evidence.write_json("environment.json", &environment)?;
    let identity = identity_evidence(&options)?;
    evidence.write_json("identity.json", &identity)?;

    // A failed discovery is retained with its reason, so an unavailable
    // cell says why rather than looking like a missing environment.
    let topology = capture_niri_topology().map_err(|error| error.to_string());
    evidence.write_json("topology.json", &discovery_evidence(&topology))?;
    let keyboard_layouts = capture_keyboard_layouts();
    evidence.write_json(
        "keyboard-layouts.json",
        &discovery_evidence(&keyboard_layouts),
    )?;

    let mut toolkits = Vec::new();
    for spec in SPECS {
        toolkits.push(preflight_fixture(&options, &evidence, &scratch, spec)?);
    }

    let mut cells = matrix_cells(
        &toolkits,
        topology.as_ref().ok(),
        keyboard_layouts.as_deref().ok(),
    );
    explain_failed_discovery(&mut cells, "topology.json", topology.as_ref().err());
    explain_failed_discovery(
        &mut cells,
        "keyboard-layouts.json",
        keyboard_layouts.as_ref().err(),
    );
    let matrix_admission = MatrixAdmissionRecord {
        schema_version: CONFORMANCE_SCHEMA_VERSION,
        evidence_maturity: EvidenceMaturity::Final,
        binding_shapes_settled: true,
        fixture_release: FIXTURE_RELEASE.to_owned(),
        generated_at: generated_at()?,
        finalisation_blockers: Vec::new(),
        cells,
    };
    matrix_admission.validate()?;
    evidence.write_json("matrix-admission.json", &matrix_admission)?;
    let scenario_readiness =
        scenario_readiness(&toolkits, topology.is_ok(), options.finalisation_blocker())?;
    evidence.write_json("scenario-readiness.json", &scenario_readiness)?;

    let privacy_marker = format!("waldo-private-marker-{:016x}", options.seed);
    evidence.write_json(
        "privacy-challenge.json",
        &json!({
            "label": "generated-marker",
            "length": privacy_marker.len(),
            "sha256": crate::digest::sha256_bytes(privacy_marker.as_bytes())?,
        }),
    )?;
    let privacy_scan =
        evidence.scan_for_payloads(&[("generated-marker", privacy_marker.as_bytes())])?;
    evidence.write_json("privacy-scan.json", &privacy_scan)?;

    scratch.remove()?;
    let scratch_removed = !scratch_path.exists();
    let summary = PreflightSummary {
        evidence_maturity: EvidenceMaturity::Provisional,
        binding_shapes_settled: true,
        fixture_release: FIXTURE_RELEASE.to_owned(),
        matrix_admission,
        scenario_readiness,
        toolkits,
        scratch_removed,
        privacy_scan,
        finalisation_blockers: vec![options.finalisation_blocker().to_owned()],
    };
    evidence.write_json("summary.json", &summary)?;
    Ok(summary)
}

fn preflight_fixture(
    options: &Options,
    evidence: &PrivateRoot,
    scratch: &PrivateRoot,
    spec: FixtureSpec,
) -> Result<ToolkitPreflight, Box<dyn std::error::Error>> {
    let evidence_prefix = format!("toolkits/{}", spec.name);
    let scratch_prefix = format!("toolkits/{}", spec.name);
    scratch.create_directory(&scratch_prefix)?;
    let state = scratch.path().join(&scratch_prefix).join("state.json");
    let events = scratch.path().join(&scratch_prefix).join("events.jsonl");
    let control_relative = format!("{scratch_prefix}/control.json");
    let control = scratch.write_json(&control_relative, &json!({"sequence": 0}))?;

    let probe = probe_descriptor(options, spec);
    evidence.write_json(format!("{evidence_prefix}/probe.json"), &probe)?;
    let (descriptor, probe_error) = match probe {
        Ok(descriptor) => (Some(descriptor), None),
        Err(error) => (None, Some(error)),
    };
    // The probe must describe a valid fixture, and the one requested: a
    // descriptor for another toolkit or route is not credited to this one.
    let descriptor_problem = match &descriptor {
        Some(descriptor) => match descriptor.validate() {
            Err(error) => Some(format!("probe descriptor is invalid: {error}")),
            Ok(())
                if descriptor.toolkit != spec.toolkit
                    || descriptor.display_route != spec.display_route =>
            {
                Some(format!(
                    "probe describes {:?} on {:?}, not the requested {:?} on {:?}",
                    descriptor.toolkit, descriptor.display_route, spec.toolkit, spec.display_route
                ))
            }
            Ok(()) => None,
        },
        None => None,
    };
    let descriptor_valid = descriptor.is_some() && descriptor_problem.is_none();
    let mut result = ToolkitPreflight {
        toolkit: spec.toolkit,
        display_route: spec.display_route,
        descriptor_valid,
        runtime_backend: None,
        graphical_launch_attempted: false,
        final_consumer_ready: false,
        event_log_valid: false,
        event_count: 0,
        event_log_sha256: None,
        compositor_window_seen: false,
        window_owned_by_fixture: None,
        x11_root_window_seen: (spec.display_route == DisplayRoute::Xwayland).then_some(false),
        cleanup_complete: true,
        limitation: probe_error.or(descriptor_problem),
        evidence: vec![
            "identity.json".to_owned(),
            format!("{evidence_prefix}/probe.json"),
        ],
    };

    if !descriptor_valid || options.probe_only {
        if options.probe_only && result.limitation.is_none() {
            result.limitation = Some("graphical launch was explicitly disabled".to_owned());
        }
        evidence.write_json(format!("{evidence_prefix}/result.json"), &result)?;
        result
            .evidence
            .push(format!("{evidence_prefix}/result.json"));
        return Ok(result);
    }

    if let Some(missing) = missing_display_prerequisite(spec.display_route) {
        result.limitation = Some(missing);
        evidence.write_json(format!("{evidence_prefix}/result.json"), &result)?;
        result
            .evidence
            .push(format!("{evidence_prefix}/result.json"));
        return Ok(result);
    }

    result.graphical_launch_attempted = true;
    let log = evidence.create_file(format!("{evidence_prefix}/fixture-output.log"))?;
    let mut child = match launch_fixture(options, spec, &state, &events, &control, log) {
        Ok(child) => child,
        Err(error) => {
            result.limitation = Some(format!("fixture launch failed: {error}"));
            evidence.write_json(format!("{evidence_prefix}/result.json"), &result)?;
            result
                .evidence
                .push(format!("{evidence_prefix}/result.json"));
            return Ok(result);
        }
    };

    let probe = (|| -> Result<(), Box<dyn std::error::Error>> {
        match wait_for_state(&state, Duration::from_secs(8)) {
            Ok(fixture_state) => {
                let expected = descriptor
                    .as_ref()
                    .expect("validated descriptor is present");
                fixture_state.validate()?;
                if &fixture_state.descriptor != expected {
                    result.limitation =
                        Some("live fixture descriptor differs from API probe".to_owned());
                } else if fixture_state.ready {
                    result.runtime_backend = Some(fixture_state.runtime_backend.clone());
                    result.final_consumer_ready = true;
                    let title = &fixture_state.descriptor.title;
                    match wait_for_window(|| niri_window_client(title)) {
                        Ok(client) => {
                            result.compositor_window_seen = client.is_some();
                            result.window_owned_by_fixture = client
                                .flatten()
                                .and_then(|pid| process_descends_from(pid, child.child.id()));
                        }
                        Err(error) => {
                            result.limitation = Some(format!("Niri window probe failed: {error}"));
                        }
                    }
                    if spec.display_route == DisplayRoute::Xwayland {
                        match wait_for_window(|| {
                            x11_window_seen(title).map(|seen| seen.then_some(()))
                        }) {
                            Ok(seen) => result.x11_root_window_seen = Some(seen.is_some()),
                            Err(error) => {
                                result.limitation =
                                    Some(format!("X11 window probe failed: {error}"));
                            }
                        }
                    }
                    evidence.write_json(format!("{evidence_prefix}/state.json"), &fixture_state)?;
                    result
                        .evidence
                        .push(format!("{evidence_prefix}/state.json"));
                }
            }
            Err(error) => result.limitation = Some(error),
        }

        Ok(())
    })();
    if let Err(error) = probe {
        record_limitation(&mut result, format!("fixture inspection failed: {error}"));
    }

    let asked = scratch
        .write_json(&control_relative, &json!({"sequence": 1, "action": "quit"}))
        .map(drop)
        .map_err(Into::into);
    let cleanup = quit_fixture(&mut child, asked);
    result.cleanup_complete = cleanup.is_ok();
    match cleanup {
        Ok(Some(problem)) => record_limitation(&mut result, problem),
        Ok(None) => {}
        Err(error) => record_limitation(&mut result, format!("fixture cleanup failed: {error}")),
    }
    // Once reaped, a writer cannot finish a partial line. Hash the same
    // bytes that were checked so the count and digest describe one journal.
    if result.cleanup_complete {
        match fs::read_to_string(&events) {
            Ok(contents) => match finished_fixture_events(&contents) {
                Ok(count) => {
                    result.event_log_valid = true;
                    result.event_count = count as u64;
                    result.event_log_sha256 =
                        Some(crate::digest::sha256_bytes(contents.as_bytes())?);
                }
                Err(error) => record_limitation(
                    &mut result,
                    format!("fixture event log is invalid: {error}"),
                ),
            },
            Err(error) => record_limitation(
                &mut result,
                format!("fixture event log could not be read: {error}"),
            ),
        }
    }
    if result.limitation.is_none() && result.final_consumer_ready && !result.compositor_window_seen
    {
        result.limitation =
            Some("fixture became ready but no matching Niri window was observed".to_owned());
    }
    // A probe that failed has already said so; its limitation is kept, not
    // replaced by a negative result it never reached.
    if result.compositor_window_seen && result.limitation.is_none() {
        match (spec.display_route, result.window_owned_by_fixture) {
            (_, None) => {
                result.limitation = Some("Niri named no client process for the fixture window, or its ancestry could not be read, so its display route was not seen".to_owned());
            }
            (DisplayRoute::NativeWayland, Some(false)) => {
                result.limitation = Some("Niri names another process than the fixture as the window's client, so the fixture did not reach Niri as a native Wayland client".to_owned());
            }
            (DisplayRoute::Xwayland, Some(true)) => {
                result.limitation = Some("Niri names the fixture as the window's client, so the fixture reached Niri as a native Wayland client, not through X11".to_owned());
            }
            _ => {}
        }
    }
    if result.compositor_window_seen
        && result.limitation.is_none()
        && spec.display_route == DisplayRoute::Xwayland
        && result.x11_root_window_seen != Some(true)
    {
        result.limitation = Some(
            "the X server's client list and window tree did not show the fixture window".to_owned(),
        );
    }
    if result.limitation.is_none()
        && spec.display_route == DisplayRoute::Xwayland
        && let Some(backend) = &result.runtime_backend
        && backend != "xcb"
    {
        result.limitation = Some(format!(
            "the XWayland fixture used runtime backend {backend} instead of xcb"
        ));
    }
    evidence.write_json(format!("{evidence_prefix}/result.json"), &result)?;
    result
        .evidence
        .push(format!("{evidence_prefix}/result.json"));
    Ok(result)
}

/// Waits for a fixture asked to quit, and ends one that could not be asked.
/// Returns what was wrong with how it went, or why it may still be there.
fn quit_fixture(
    child: &mut ChildGuard,
    asked: Result<(), Box<dyn std::error::Error>>,
) -> Result<Option<String>, Box<dyn std::error::Error>> {
    if asked.is_ok() {
        return Ok(finish_fixture(child, Duration::from_secs(3))?);
    }
    after_checks(
        asked.map(|()| None),
        "terminating the preflight fixture",
        || Ok(child.terminate_checked()?),
    )
}

fn finish_fixture(child: &mut ChildGuard, grace: Duration) -> std::io::Result<Option<String>> {
    let deadline = Instant::now() + grace;
    loop {
        if let Some(status) = child.child.try_wait()? {
            // Anything the fixture started goes with it.
            child.terminate_checked()?;
            return Ok(
                (!status.success()).then(|| format!("fixture exited unsuccessfully: {status}"))
            );
        }
        if Instant::now() >= deadline {
            child.terminate_checked()?;
            return Ok(Some(
                "fixture did not quit before the deadline and was terminated".to_owned(),
            ));
        }
        thread::sleep(Duration::from_millis(25));
    }
}

fn finished_fixture_events(contents: &str) -> Result<usize, Box<dyn std::error::Error>> {
    if !contents.is_empty() && !contents.ends_with('\n') {
        return Err("journal ends with an unterminated event line".into());
    }
    Ok(complete_fixture_events(contents)?.len())
}

fn record_limitation(result: &mut ToolkitPreflight, problem: String) {
    match &mut result.limitation {
        Some(previous) => {
            previous.push_str(". ");
            previous.push_str(&problem);
        }
        None => result.limitation = Some(problem),
    }
}

fn probe_descriptor(options: &Options, spec: FixtureSpec) -> Result<FixtureDescriptor, String> {
    let mut command = spec.command(
        &options.fixture_directory,
        &options.python,
        &options.electron,
        options.seed,
    );
    let output = command
        .arg("--probe-api")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|error| {
            format!(
                "could not run the {:?} fixture API probe with {}: {error}",
                spec.toolkit,
                command.get_program().to_string_lossy()
            )
        })?;
    if !output.status.success() {
        return Err(format!(
            "API probe exited {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    serde_json::from_slice(&output.stdout).map_err(|error| format!("invalid probe JSON: {error}"))
}

fn launch_fixture(
    options: &Options,
    spec: FixtureSpec,
    state: &Path,
    events: &Path,
    control: &Path,
    log: std::fs::File,
) -> Result<ChildGuard, std::io::Error> {
    ChildGuard::spawn_group(
        spec.command(
            &options.fixture_directory,
            &options.python,
            &options.electron,
            options.seed,
        )
        .args(["--state", state.to_string_lossy().as_ref()])
        .args(["--events", events.to_string_lossy().as_ref()])
        .args(["--control", control.to_string_lossy().as_ref()])
        // The fixture's diagnostics are kept with its result, not printed
        // among the verifier's own output.
        .stderr(log),
    )
}

fn wait_for_state(path: &Path, timeout: Duration) -> Result<FixtureState, String> {
    crate::fixture_poll::poll_json(
        path,
        timeout,
        Duration::from_millis(25),
        |state: &FixtureState| state.ready,
    )
}

/// Polls a window probe for two seconds. A probe that finds the window
/// ends the wait with what it found; one that keeps failing reports its
/// last error, so a broken discovery channel is not mistaken for an absent
/// window.
fn wait_for_window<T>(probe: impl Fn() -> Result<Option<T>, String>) -> Result<Option<T>, String> {
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut last_error = None;
    while Instant::now() < deadline {
        match probe() {
            Ok(Some(found)) => return Ok(Some(found)),
            Ok(None) => last_error = None,
            Err(error) => last_error = Some(error),
        }
        thread::sleep(Duration::from_millis(25));
    }
    last_error.map_or(Ok(None), Err)
}

/// The one window titled `title`, if Niri shows exactly one, with the
/// process Niri names as its client where it names one.
fn niri_window_client(title: &str) -> Result<Option<Option<i32>>, String> {
    let mut socket = Socket::connect().map_err(|error| format!("connect to Niri: {error}"))?;
    let Response::Windows(windows) = socket
        .send(Request::Windows)
        .map_err(|error| format!("ask Niri for windows: {error}"))??
    else {
        return Err("Niri returned an unexpected response to Windows".to_owned());
    };
    match windows
        .iter()
        .filter(|window| window.title.as_deref() == Some(title))
        .collect::<Vec<_>>()
        .as_slice()
    {
        [window] => Ok(Some(window.pid)),
        _ => Ok(None),
    }
}

/// Whether `pid` is `ancestor` or a process descended from it, read from
/// each process's parent in `/proc`. A launcher that execs keeps the pid;
/// one that forks leaves the client a descendant. `None` where a parent
/// could not be read, as when a process in the chain has exited, since
/// the answer is then unknown rather than no.
fn process_descends_from(pid: i32, ancestor: u32) -> Option<bool> {
    let mut current = pid;
    // Bounded, so a parent chain read while processes come and go cannot
    // loop.
    for _ in 0..64 {
        if u32::try_from(current) == Ok(ancestor) {
            return Some(true);
        }
        match process_stat(current)?.parent {
            parent if parent > 1 => current = parent,
            _ => return Some(false),
        }
    }
    None
}

/// Runs an X11 query tool, failing when it cannot run or reports failure.
fn x11_query(program: &str, arguments: &[&str]) -> Result<String, String> {
    let output = Command::new(program)
        .args(arguments)
        .output()
        .map_err(|error| format!("could not run {program}: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "{program} {} failed: {}",
            arguments.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn x11_window_seen(title: &str) -> Result<bool, String> {
    let root = x11_query("xprop", &["-root", "_NET_CLIENT_LIST"])?;
    for window in root
        .split(|character: char| character == ',' || character.is_whitespace())
        .filter(|value| value.starts_with("0x"))
    {
        if x11_query("xprop", &["-id", window, "_NET_WM_NAME", "WM_NAME"])?.contains(title) {
            return Ok(true);
        }
    }
    Ok(x11_query("xwininfo", &["-root", "-tree"])?.contains(title))
}

/// The retained record of a discovery: its value, or why it failed.
fn discovery_evidence<T: Serialize>(discovery: &Result<T, String>) -> serde_json::Value {
    match discovery {
        Ok(value) => json!({"value": value}),
        Err(error) => json!({"error": error}),
    }
}

/// Gives every unavailable cell resting on a failed discovery that
/// discovery's error as its reason.
fn explain_failed_discovery(
    cells: &mut [MatrixCellAdmission],
    evidence: &str,
    error: Option<&String>,
) {
    let Some(error) = error else {
        return;
    };
    for cell in cells
        .iter_mut()
        .filter(|cell| cell.outcome == AdmissionOutcome::Unavailable && cell.evidence == [evidence])
    {
        cell.reason = Some(format!("{evidence} discovery failed: {error}"));
    }
}

fn matrix_cells(
    toolkits: &[ToolkitPreflight],
    topology: Option<&TopologySnapshot>,
    keyboard_layouts: Option<&[String]>,
) -> Vec<MatrixCellAdmission> {
    let mut cells = toolkits
        .iter()
        .map(|toolkit| {
            let available = toolkit.admitted();
            MatrixCellAdmission {
                dimension: "toolkit".to_owned(),
                value: format!("{:?}", toolkit.toolkit).to_lowercase(),
                outcome: if available {
                    AdmissionOutcome::Available
                } else {
                    AdmissionOutcome::Unavailable
                },
                reason: (!available).then(|| {
                    toolkit.limitation.clone().unwrap_or_else(|| {
                        "fixture preflight did not reach every oracle".to_owned()
                    })
                }),
                evidence: toolkit.evidence.clone(),
            }
        })
        .collect::<Vec<_>>();

    let logical = topology
        .map(|topology| {
            topology
                .outputs
                .iter()
                .filter_map(|output| output.logical)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let topology_evidence = vec!["topology.json".to_owned()];
    cells.push(admission(
        "output_count",
        "two_or_more",
        logical.len() >= 2,
        "fewer than two active logical outputs were discovered",
        &topology_evidence,
    ));
    cells.push(admission(
        "scale",
        "1.0",
        logical
            .iter()
            .any(|output| (output.scale - 1.0).abs() < 0.001),
        "no scale-1.0 output was discovered",
        &topology_evidence,
    ));
    cells.push(admission(
        "scale",
        "fractional",
        logical
            .iter()
            .any(|output| (output.scale - output.scale.round()).abs() >= 0.001),
        "no fractional-scale output is present in the admitted topology",
        &topology_evidence,
    ));
    cells.push(admission(
        "scale",
        "2.0",
        logical
            .iter()
            .any(|output| (output.scale - 2.0).abs() < 0.001),
        "no scale-2.0 output is present in the admitted topology",
        &topology_evidence,
    ));
    cells.push(admission(
        "transform",
        "rotated_or_flipped",
        logical
            .iter()
            .any(|output| output.transform != TopologyTransform::Normal),
        "all admitted outputs use the normal transform",
        &topology_evidence,
    ));
    cells.push(admission(
        "topology",
        "negative_origin",
        logical.iter().any(|output| output.x < 0 || output.y < 0),
        "the admitted topology contains no negative logical origin",
        &topology_evidence,
    ));
    cells.push(admission(
        "topology",
        "gap",
        topology_has_gap(&logical),
        "the admitted topology contains no inter-output gap",
        &topology_evidence,
    ));

    let layout_evidence = vec!["keyboard-layouts.json".to_owned()];
    cells.push(admission(
        "keyboard_layout",
        "second_layout",
        keyboard_layouts.is_some_and(|layouts| layouts.len() >= 2),
        "Niri reports fewer than two configured keyboard layouts",
        &layout_evidence,
    ));

    for (dimension, value, reason) in [
        (
            "layout_change",
            "hot_plug",
            "preflight has no probe for a disposable hot-plug provider",
        ),
        (
            "clipboard",
            "manager_present",
            "preflight has no probe for a deterministic clipboard manager",
        ),
        (
            "accessibility",
            "successful_focus",
            "preflight has no probe for an AT-SPI consumer that accepts Focus",
        ),
        (
            "lifecycle",
            "disruptive_session",
            "preflight has no probe for a disposable desktop session",
        ),
    ] {
        cells.push(admission(
            dimension,
            value,
            false,
            reason,
            &["environment.json".to_owned()],
        ));
    }
    cells
}

fn scenario_readiness(
    toolkits: &[ToolkitPreflight],
    topology_available: bool,
    blocker: &str,
) -> Result<ScenarioReadinessRecord, Box<dyn std::error::Error>> {
    let available = toolkits
        .iter()
        .filter(|toolkit| toolkit.admitted())
        .map(|toolkit| toolkit.toolkit)
        .collect::<std::collections::BTreeSet<_>>();
    let any_fixture = !available.is_empty();
    let all_toolkits = [
        FixtureToolkit::Gtk,
        FixtureToolkit::Qt,
        FixtureToolkit::Electron,
        FixtureToolkit::Xwayland,
    ]
    .into_iter()
    .all(|toolkit| available.contains(&toolkit));
    let common_blockers = vec![blocker.to_owned()];

    let scenarios = vec![
        scenario(
            "pointer-consumers",
            &[
                "pointer move",
                "buttons",
                "click count",
                "drag",
                "path",
                "scroll",
            ],
            &["fixture event JSONL", "fixture counters"],
            any_fixture,
            "no toolkit fixture completed its live preflight",
            &common_blockers,
        ),
        scenario(
            "keyboard-and-text-consumers",
            &["key press/release", "key chord", "virtual-keyboard text"],
            &[
                "physical-key event order",
                "logical-key digest",
                "text length and digest",
            ],
            any_fixture,
            "no toolkit fixture completed its live preflight",
            &common_blockers,
        ),
        scenario(
            "wait-and-capture-consumers",
            &["delayed predicate", "timeout", "capture"],
            &[
                "fixture phase and counters",
                "fixture visual marker",
                "process state",
            ],
            any_fixture,
            "no toolkit fixture completed its live preflight",
            &common_blockers,
        ),
        scenario(
            "window-and-workspace-consumers",
            &["window focus/move/resize/close", "workspace focus/move"],
            &[
                "Niri window/workspace state",
                "fixture identity and readiness state",
            ],
            any_fixture && topology_available,
            "a toolkit fixture or independent Niri topology is unavailable",
            &common_blockers,
        ),
        scenario(
            "boundary-target-consumers",
            &["image edges", "small targets", "model-image mapping"],
            &[
                "deterministic boundary targets",
                "fixture-local pointer coordinates",
            ],
            any_fixture,
            "no toolkit fixture completed its live preflight",
            &common_blockers,
        ),
        scenario(
            "coherent-mixed-batch-primitives",
            &[
                "pointer",
                "click or drag",
                "text or chord",
                "wait",
                "capture",
            ],
            &[
                "ordered fixture events",
                "fixture state digest",
                "visual marker",
            ],
            any_fixture,
            "no toolkit fixture completed its live preflight",
            &common_blockers,
        ),
        scenario(
            "mixed-toolkit-journey-primitives",
            &[
                "GTK segment",
                "Qt segment",
                "Electron segment",
                "XWayland segment",
            ],
            &[
                "four independent fixture states",
                "four toolkit event streams",
            ],
            all_toolkits,
            "not every GTK, Qt, Electron, and XWayland fixture completed preflight",
            &common_blockers,
        ),
    ];
    let record = ScenarioReadinessRecord {
        schema_version: CONFORMANCE_SCHEMA_VERSION,
        evidence_maturity: EvidenceMaturity::Provisional,
        generated_at: generated_at()?,
        scenarios,
    };
    record.validate()?;
    Ok(record)
}

fn scenario(
    id: &str,
    action_families: &[&str],
    final_consumers: &[&str],
    ready: bool,
    unavailable_reason: &str,
    blockers: &[String],
) -> ScenarioPrimitiveReadiness {
    ScenarioPrimitiveReadiness {
        id: id.to_owned(),
        action_families: action_families
            .iter()
            .map(|value| (*value).to_owned())
            .collect(),
        final_consumers: final_consumers
            .iter()
            .map(|value| (*value).to_owned())
            .collect(),
        outcome: if ready {
            PrimitiveOutcome::Ready
        } else {
            PrimitiveOutcome::Unavailable
        },
        reason: (!ready).then(|| unavailable_reason.to_owned()),
        evidence: vec![
            "matrix-admission.json".to_owned(),
            "identity.json".to_owned(),
        ],
        binding_dependent_finalisation: blockers.to_vec(),
    }
}

fn admission(
    dimension: &str,
    value: &str,
    available: bool,
    unavailable_reason: &str,
    evidence: &[String],
) -> MatrixCellAdmission {
    MatrixCellAdmission {
        dimension: dimension.to_owned(),
        value: value.to_owned(),
        outcome: if available {
            AdmissionOutcome::Available
        } else {
            AdmissionOutcome::Unavailable
        },
        reason: (!available).then(|| unavailable_reason.to_owned()),
        evidence: evidence.to_vec(),
    }
}

fn topology_has_gap(outputs: &[waldo_verification::TopologyRect]) -> bool {
    for (index, left) in outputs.iter().enumerate() {
        for right in outputs.iter().skip(index + 1) {
            let horizontal_overlap =
                left.y < right.y + right.height as i32 && right.y < left.y + left.height as i32;
            let vertical_overlap =
                left.x < right.x + right.width as i32 && right.x < left.x + left.width as i32;
            if horizontal_overlap {
                let gap = if left.x <= right.x {
                    right.x - (left.x + left.width as i32)
                } else {
                    left.x - (right.x + right.width as i32)
                };
                if gap > 0 {
                    return true;
                }
            }
            if vertical_overlap {
                let gap = if left.y <= right.y {
                    right.y - (left.y + left.height as i32)
                } else {
                    left.y - (right.y + right.height as i32)
                };
                if gap > 0 {
                    return true;
                }
            }
        }
    }
    false
}

fn capture_keyboard_layouts() -> Result<Vec<String>, String> {
    let mut socket = Socket::connect().map_err(|error| error.to_string())?;
    let response = socket
        .send(Request::KeyboardLayouts)
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())?;
    let Response::KeyboardLayouts(layouts) = response else {
        return Err("Niri returned an unexpected keyboard-layout response".to_owned());
    };
    Ok(layouts.names)
}

fn missing_display_prerequisite(route: DisplayRoute) -> Option<String> {
    match route {
        DisplayRoute::NativeWayland if std::env::var_os("WAYLAND_DISPLAY").is_none() => {
            Some("WAYLAND_DISPLAY is absent from the verifier environment".to_owned())
        }
        DisplayRoute::Xwayland if std::env::var_os("DISPLAY").is_none() => {
            Some("DISPLAY is absent from the verifier environment".to_owned())
        }
        _ => None,
    }
}

fn environment_evidence() -> serde_json::Value {
    let names = [
        "WAYLAND_DISPLAY",
        "DISPLAY",
        "NIRI_SOCKET",
        "DBUS_SESSION_BUS_ADDRESS",
    ];
    let values = names
        .into_iter()
        .map(|name| {
            (
                name.to_owned(),
                json!({"present": std::env::var_os(name).is_some()}),
            )
        })
        .collect::<serde_json::Map<_, _>>();
    json!({"variables": values})
}

fn identity_evidence(options: &Options) -> Result<PreflightIdentity, Box<dyn std::error::Error>> {
    let commit = command_text(Command::new("git").args(["rev-parse", "HEAD"]))?;
    let verification_diff = Command::new("git")
        .args([
            "diff",
            "--binary",
            "HEAD",
            "--",
            "crates/waldo-verification",
        ])
        .output()?;
    if !verification_diff.status.success() {
        return Err(format!(
            "git diff failed: {}",
            String::from_utf8_lossy(&verification_diff.stderr).trim()
        )
        .into());
    }
    let verification_status = Command::new("git")
        .args([
            "status",
            "--porcelain=v1",
            "--untracked-files=all",
            "--",
            "crates/waldo-verification",
        ])
        .output()?;
    if !verification_status.status.success() {
        return Err(format!(
            "git status failed: {}",
            String::from_utf8_lossy(&verification_status.stderr).trim()
        )
        .into());
    }
    let python_path = command_text(
        Command::new(&options.python).args(["-c", "import sys; print(sys.executable)"]),
    )?;
    let current_exe = std::env::current_exe()?;
    let mut paths = vec![
        ("waldo-verification", current_exe),
        ("python", PathBuf::from(python_path)),
        (
            "interaction-common",
            options.fixture_directory.join("interaction_common.py"),
        ),
        (
            "interaction-gtk",
            options.fixture_directory.join("interaction_gtk.py"),
        ),
        (
            "interaction-qt",
            options.fixture_directory.join("interaction_qt.py"),
        ),
        (
            "interaction-electron-main",
            options.fixture_directory.join("interaction_electron.js"),
        ),
        (
            "interaction-electron-page",
            options.fixture_directory.join("interaction_electron.html"),
        ),
    ];
    if let Some(electron) = program_path(&options.electron, std::env::var_os("PATH").as_deref())? {
        paths.push(("electron", electron));
    }
    let files = paths
        .into_iter()
        .map(|(name, path)| {
            Ok(FileIdentity {
                name: name.to_owned(),
                path: path.display().to_string(),
                sha256: crate::digest::sha256_file(&path)?,
            })
        })
        .collect::<Result<Vec<_>, Box<dyn std::error::Error>>>()?;
    Ok(PreflightIdentity {
        commit,
        working_tree_dirty: !verification_status.stdout.is_empty(),
        verification_diff_sha256: crate::digest::sha256_bytes(&verification_diff.stdout)?,
        files,
    })
}

fn command_text(command: &mut Command) -> Result<String, Box<dyn std::error::Error>> {
    let output = command.output()?;
    if !output.status.success() {
        return Err(format!(
            "command failed with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )
        .into());
    }
    let value = String::from_utf8(output.stdout)?.trim().to_owned();
    if value.is_empty() {
        return Err("command returned an empty identity".into());
    }
    Ok(value)
}

/// The file a program name runs, found the way `Command` finds it: a name
/// containing a slash names a file directly, and a bare name is searched for
/// as an executable file in each `PATH` directory in turn. An absent runtime
/// has no file identity. The fixture probe records its launch error.
fn program_path(
    program: &Path,
    search_path: Option<&std::ffi::OsStr>,
) -> std::io::Result<Option<PathBuf>> {
    use std::os::unix::fs::PermissionsExt;
    if program.as_os_str().as_encoded_bytes().contains(&b'/') {
        return match fs::metadata(program) {
            Ok(metadata) if metadata.is_file() => Ok(Some(program.to_owned())),
            Ok(_) => Ok(None),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        };
    }
    Ok(std::env::split_paths(search_path.unwrap_or_default())
        .map(|directory| directory.join(program))
        .find(|candidate| {
            fs::metadata(candidate).is_ok_and(|metadata| {
                metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
            })
        }))
}

fn generated_at() -> Result<String, std::time::SystemTimeError> {
    Ok(format!(
        "unix-ns:{}",
        SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use waldo_verification::TopologyRect;

    fn output(x: i32, y: i32, width: u32, height: u32) -> TopologyRect {
        TopologyRect {
            x,
            y,
            width,
            height,
            scale: 1.0,
            transform: TopologyTransform::Normal,
        }
    }

    #[test]
    fn fixture_cleanup_records_natural_failure_and_forced_termination() {
        for (code, expected) in [
            (0, None),
            (7, Some("fixture exited unsuccessfully: exit status: 7")),
        ] {
            let mut child =
                ChildGuard::spawn_group(Command::new("sh").args(["-c", &format!("exit {code}")]))
                    .unwrap();
            child.child.wait().unwrap();
            let problem = finish_fixture(&mut child, Duration::ZERO).unwrap();
            assert_eq!(problem.as_deref(), expected);
        }
        let mut child = ChildGuard::spawn_group(Command::new("sleep").arg("30")).unwrap();
        let problem = finish_fixture(&mut child, Duration::ZERO).unwrap().unwrap();
        assert!(problem.contains("was terminated"));
        assert!(child.child.try_wait().unwrap().is_some());
    }

    #[test]
    fn a_fixture_that_cannot_be_asked_to_quit_is_ended_before_its_guard_goes() {
        let mut child = ChildGuard::spawn_group(Command::new("sleep").arg("30")).unwrap();
        let error = quit_fixture(&mut child, Err("the control file was refused".into()))
            .unwrap_err()
            .to_string();
        assert_eq!(error, "the control file was refused");
        let pid = i32::try_from(child.child.id()).unwrap();
        assert!(process_stat(pid).is_none(), "the fixture was not reaped");
    }

    #[test]
    fn only_a_preflight_run_alone_says_the_campaign_has_not_run() {
        let mut options = Options {
            evidence_directory: PathBuf::new(),
            fixture_directory: PathBuf::new(),
            python: PathBuf::new(),
            electron: PathBuf::new(),
            seed: 0,
            probe_only: false,
            within_campaign: false,
        };
        for (within_campaign, says_not_run) in [(false, true), (true, false)] {
            options.within_campaign = within_campaign;
            let record = scenario_readiness(&[], false, options.finalisation_blocker()).unwrap();
            for scenario in record.scenarios {
                let [blocker] = scenario.binding_dependent_finalisation.as_slice() else {
                    panic!("each scenario has one blocker");
                };
                assert_eq!(blocker.contains("has not run"), says_not_run, "{blocker}");
            }
        }
    }

    #[test]
    fn an_unterminated_event_is_allowed_only_while_the_journal_can_grow() {
        let truncated = "{\"schema_version\":";
        assert!(complete_fixture_events(truncated).unwrap().is_empty());
        assert!(
            finished_fixture_events(truncated)
                .unwrap_err()
                .to_string()
                .contains("unterminated")
        );
        assert_eq!(finished_fixture_events("").unwrap(), 0);
    }

    #[test]
    fn missing_electron_is_unavailable_in_the_matrix_and_its_journey() {
        let root = PrivateRoot::create_scratch("missing-electron").unwrap();
        let evidence = PrivateRoot::create_scratch("missing-electron-evidence").unwrap();
        let spec = SPECS
            .into_iter()
            .find(|spec| spec.toolkit == FixtureToolkit::Electron)
            .unwrap();
        let electron = root.path().join("missing-electron");
        let options = Options {
            evidence_directory: evidence.path().to_owned(),
            fixture_directory: root.path().to_owned(),
            python: "python3".into(),
            electron: electron.clone(),
            seed: 0,
            probe_only: false,
            within_campaign: false,
        };
        let preflight = preflight_fixture(&options, &evidence, &root, spec).unwrap();
        let reason = preflight.limitation.as_deref().unwrap();
        assert!(reason.contains(&format!(
            "Electron fixture API probe with {}",
            electron.display()
        )));
        assert!(reason.contains("No such file or directory"));
        assert!(!preflight.graphical_launch_attempted);
        let matrix = matrix_cells(std::slice::from_ref(&preflight), None, None);
        let cell = matrix
            .iter()
            .find(|cell| cell.dimension == "toolkit" && cell.value == "electron")
            .unwrap();
        assert_eq!(cell.outcome, AdmissionOutcome::Unavailable);
        assert_eq!(cell.reason.as_deref(), Some(reason));
        let journey = crate::final_campaign::toolkit_journey_cell(spec, Some(&preflight));
        assert_eq!(
            journey.outcome,
            waldo_verification::CampaignOutcome::Unavailable
        );
        assert_eq!(journey.reason.as_deref(), Some(reason));
        let result =
            fs::read_to_string(evidence.path().join("toolkits/electron/result.json")).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&result).unwrap()["limitation"],
            reason
        );
    }

    #[test]
    fn program_path_searches_path_for_bare_names_and_keeps_explicit_paths() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!(
            "waldo-program-path-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let empty = root.join("empty");
        let bin = root.join("bin");
        fs::create_dir_all(&empty).unwrap();
        fs::create_dir_all(&bin).unwrap();
        let not_executable = empty.join("electron");
        fs::write(&not_executable, "").unwrap();
        let electron = bin.join("electron");
        fs::write(&electron, "").unwrap();
        fs::set_permissions(&electron, fs::Permissions::from_mode(0o755)).unwrap();
        let search = std::env::join_paths([&empty, &bin]).unwrap();

        let found = program_path(Path::new("electron"), Some(&search));
        let explicit = program_path(&electron, Some(empty.as_os_str()));
        let missing = program_path(Path::new("electron"), Some(empty.as_os_str()));
        let missing_explicit = program_path(&bin.join("missing-electron"), Some(&search));
        fs::remove_dir_all(&root).unwrap();

        assert_eq!(found.unwrap(), Some(electron.clone()));
        assert_eq!(explicit.unwrap(), Some(electron));
        assert_eq!(missing.unwrap(), None);
        assert_eq!(missing_explicit.unwrap(), None);
    }

    #[test]
    fn a_process_descends_from_itself_and_its_ancestors_only() {
        let own = std::process::id();
        let mut child = std::process::Command::new("sleep")
            .arg("5")
            .spawn()
            .unwrap();
        let child_pid = i32::try_from(child.id()).unwrap();
        let own_pid = i32::try_from(own).unwrap();

        let descends = process_descends_from(child_pid, own);
        let itself = process_descends_from(own_pid, own);
        let reversed = process_descends_from(own_pid, child.id());
        child.kill().unwrap();
        child.wait().unwrap();
        let exited = process_descends_from(child_pid, own);

        assert_eq!(descends, Some(true));
        assert_eq!(itself, Some(true));
        assert_eq!(reversed, Some(false));
        assert_eq!(exited, None);
    }

    #[test]
    fn gap_detection_distinguishes_contiguous_and_separated_outputs() {
        assert!(!topology_has_gap(&[
            output(0, 0, 100, 100),
            output(100, 0, 100, 100),
        ]));
        assert!(topology_has_gap(&[
            output(0, 0, 100, 100),
            output(120, 0, 100, 100),
        ]));
    }
}
