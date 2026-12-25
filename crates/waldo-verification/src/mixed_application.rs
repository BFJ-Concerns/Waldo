//! The mixed-application task: one journey on the campaign's live desktop
//! through the GTK, Qt, Electron and XWayland fixtures at once. It invokes
//! an accessibility action in GTK; clicks Qt's entry at a place found in a
//! frame, types there and copies; pastes into Electron; and, in XWayland,
//! has an Act refused once the window it was grounded on has moved, then
//! observes again and makes the same Act good.
//!
//! Every step is judged twice and recorded both ways: by what Waldo's
//! receipt reported dispatched, and by what the fixture's own state shows
//! completed. A step passes only when the two agree with what the step
//! intended; a receipt alone never passes one. The scenario is the
//! campaign's own, not an agent's: the agent journeys are judged elsewhere.

use std::{
    path::Path,
    thread,
    time::{Duration, Instant},
};

use niri_ipc::{
    Action as NiriAction, PositionChange, Request, Response, SizeChange, socket::Socket,
};
use serde::Serialize;
use serde_json::{Value, json};
use waldo_protocol::ApplicationOutcome;
use waldo_verification::{CampaignCell, CampaignOutcome, FixtureState, FixtureToolkit};

use crate::{
    final_campaign::{
        FixturePaths, Options, fixture_paths, fixture_window, launch_fixture, make_window_floating,
        observe_targets, point, receipts_executed_in_order, wait_for_fixture_state,
    },
    outside_in::{
        RuntimeHarness, accessibility_action, act_failure, failure, focus_niri_window,
        note_failure, observe_window_with_accessibility, parse_observation, stop_after_failure,
        tool_succeeded, write_redacted_response,
    },
    owned_process::ChildGuard,
    toolkit_fixtures::{FixtureSpec, SPECS},
    toolkit_preflight::ToolkitPreflight,
};

pub(crate) const CELL_ID: &str = "mixed-application-task";
pub(crate) const DIRECTORY: &str = "mixed-application";
const RECORD: &str = "mixed-application/task.json";
/// The GTK fixture's button whose click starts and then completes its
/// delayed state.
const DELAYED_BUTTON: &str = "Complete after a deterministic delay";
/// Seed offsets for the four fixtures, clear of the toolkit journeys'
/// `0x1000` and the coherent Act's `0x2000`.
const SEED_OFFSET: u64 = 0x1800;
/// How long a fixture is watched after a refused Act for any input that
/// reached it regardless.
const REFUSAL_SETTLE: Duration = Duration::from_millis(750);

/// The task's record: its outcome, the fixtures it could not run on, and
/// each step as dispatched and as completed.
#[derive(Debug, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MixedApplicationTask {
    pub(crate) outcome: CampaignOutcome,
    pub(crate) reason: Option<String>,
    /// The toolkits whose fixtures were not admitted, when the task could
    /// not run.
    pub(crate) unavailable_fixtures: Vec<String>,
    /// Who drove the task: the campaign's scripted scenario through the
    /// installed MCP binding, not an agent.
    driver: &'static str,
    steps: Vec<StepRecord>,
}

#[cfg(test)]
impl MixedApplicationTask {
    /// A task that ended so, with no steps to show.
    pub(crate) fn of_outcome(outcome: CampaignOutcome) -> Self {
        Self {
            outcome,
            reason: None,
            unavailable_fixtures: Vec::new(),
            driver: DRIVER,
            steps: Vec::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Step {
    /// An AT-SPI action on the GTK fixture's button.
    AccessibilityAction,
    /// A click on Qt's entry placed from the observed frame, text typed
    /// there, then select-all and copy.
    VisualActionAndCopy,
    /// A click on Electron's entry placed from its frame, then paste.
    ClipboardHandOff,
    /// An Act on XWayland cited to an observation taken before the window
    /// was moved.
    StaleActRefused,
    /// The same Act cited to a fresh observation of the moved window.
    ReObservedAct,
}

const STEPS: [Step; 5] = [
    Step::AccessibilityAction,
    Step::VisualActionAndCopy,
    Step::ClipboardHandOff,
    Step::StaleActRefused,
    Step::ReObservedAct,
];

#[derive(Clone, Debug, Serialize)]
#[serde(deny_unknown_fields)]
struct StepRecord {
    step: Step,
    fixtures: Vec<&'static str>,
    dispatched: Dispatched,
    completed: Completed,
    passed: bool,
    evidence: Vec<String>,
}

/// What Waldo's response to the step's Act reported.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Dispatched {
    /// The error code when Waldo refused the Act as a whole.
    refused: Option<String>,
    /// Why Waldo refused the Act or stopped it early, and at which action.
    failure: Option<String>,
    stop_reason: Option<String>,
    application_outcome: Option<ApplicationOutcome>,
    tool_succeeded: bool,
    /// Each receipt's status, in action order.
    receipts: Vec<String>,
    /// Whether there was one executed receipt per action, in order.
    every_action_executed: bool,
}

/// What the step's fixture showed, read from the fixture and not from Waldo.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Completed {
    /// Whether the fixture shows the step's effect: for the refused Act,
    /// whether any of its input reached the fixture anyway.
    effect_seen: bool,
    account: String,
}

impl Dispatched {
    fn from_response(response: &Value, actions: &Value) -> Self {
        let structured = &response["result"]["structuredContent"];
        let refused = (response.get("error").is_none()
            && response["result"]["isError"] == true
            && structured["type"] == "error")
            .then(|| structured["error"]["code"].as_str().map(str::to_owned))
            .flatten();
        let result = &structured["result"];
        Self {
            refused,
            failure: act_failure(response, actions),
            stop_reason: result["stop_reason"].as_str().map(str::to_owned),
            application_outcome: serde_json::from_value(result["application_outcome"].clone()).ok(),
            tool_succeeded: tool_succeeded(response, "acted"),
            receipts: result["receipts"]
                .as_array()
                .map(|receipts| {
                    receipts
                        .iter()
                        .map(|receipt| receipt["status"].as_str().unwrap_or("").to_owned())
                        .collect()
                })
                .unwrap_or_default(),
            every_action_executed: receipts_executed_in_order(
                response,
                actions.as_array().map_or(0, Vec::len),
            ),
        }
    }
}

/// Action steps require a complete dispatch, an inconclusive application
/// outcome (the requests have no closing predicate), and independent
/// evidence from the fixture. The stale Act must be refused before dispatch.
fn step_passed(step: Step, dispatched: &Dispatched, completed: &Completed) -> bool {
    match step {
        Step::StaleActRefused => {
            dispatched.refused.as_deref() == Some("geometry_changed")
                && dispatched.receipts.is_empty()
                && dispatched.stop_reason.is_none()
                && dispatched.application_outcome.is_none()
                && !completed.effect_seen
        }
        _ => {
            dispatched.tool_succeeded
                && dispatched.stop_reason.as_deref() == Some("completed")
                && dispatched.every_action_executed
                && dispatched.application_outcome == Some(ApplicationOutcome::Inconclusive)
                && completed.effect_seen
        }
    }
}

/// The task's outcome from its steps: passed only when every step ran and
/// passed and nothing went wrong around them, and otherwise failed with
/// every shortfall and error named.
fn task_outcome(steps: &[StepRecord], errors: &[String]) -> (CampaignOutcome, Option<String>) {
    let mut reasons: Vec<String> = steps
        .iter()
        .filter(|step| !step.passed)
        .map(step_shortfall)
        .collect();
    let ran: Vec<Step> = steps.iter().map(|step| step.step).collect();
    if errors.is_empty() && ran != STEPS {
        reasons.push(format!("the task ran {ran:?}, not every step"));
    }
    reasons.extend(errors.iter().cloned());
    if reasons.is_empty() {
        (CampaignOutcome::Passed, None)
    } else {
        (CampaignOutcome::Failed, Some(reasons.join("; ")))
    }
}

/// Why a step that did not pass did not.
fn step_shortfall(step: &StepRecord) -> String {
    let dispatch = &step.dispatched;
    match step.step {
        Step::StaleActRefused => format!(
            "the Act on the moved XWayland window was not refused as geometry_changed with nothing reaching the fixture: refused {:?}, {}",
            dispatch.refused, step.completed.account
        ),
        _ if !dispatch.tool_succeeded
            || dispatch.stop_reason.as_deref() != Some("completed")
            || !dispatch.every_action_executed =>
        {
            format!(
                "{:?} did not return a complete Act: {}, receipts {:?}",
                step.step,
                dispatch
                    .failure
                    .as_deref()
                    .unwrap_or("Waldo reported no failure"),
                dispatch.receipts
            )
        }
        _ if dispatch.application_outcome != Some(ApplicationOutcome::Inconclusive) => format!(
            "{:?} reported application outcome {:?} without a completion predicate",
            step.step, dispatch.application_outcome
        ),
        _ => format!(
            "{:?} was dispatched but did not complete: {}",
            step.step, step.completed.account
        ),
    }
}

/// The toolkits among the four whose fixtures were not admitted, each with
/// the limitation its admission recorded.
fn unavailable_toolkits(
    admitted: impl Fn(FixtureToolkit) -> Option<Result<(), Option<String>>>,
) -> Vec<(&'static str, String)> {
    SPECS
        .into_iter()
        .filter_map(|spec| match admitted(spec.toolkit) {
            Some(Ok(())) => None,
            Some(Err(reason)) => Some((
                spec.name,
                reason
                    .unwrap_or_else(|| "fixture did not pass exact-candidate admission".to_owned()),
            )),
            None => Some((spec.name, "no admission result".to_owned())),
        })
        .collect()
}

fn cell(task: &MixedApplicationTask, evidence: Vec<String>) -> CampaignCell {
    CampaignCell {
        id: CELL_ID.to_owned(),
        action_families: [
            "accessibility action",
            "pointer click placed from a frame",
            "virtual-keyboard text and key chords",
            "clipboard hand-off between two toolkits",
            "re-observation after induced staleness",
        ]
        .map(str::to_owned)
        .to_vec(),
        outcome: task.outcome,
        reason: task.reason.clone(),
        final_consumers: [
            "GTK delayed-state oracle",
            "Qt text digest and entry clicks",
            "Electron text digest",
            "XWayland input counters and text digest",
        ]
        .map(str::to_owned)
        .to_vec(),
        evidence,
    }
}

/// Runs the task when all four fixtures were admitted, and otherwise
/// records it unavailable with the fixtures that could not run named.
/// Returns its cell, its record, and whether its fixture processes were
/// all removed.
pub(crate) fn run(
    options: &Options,
    harness: &mut RuntimeHarness,
    admission: &[ToolkitPreflight],
) -> Result<(CampaignCell, MixedApplicationTask, bool), Box<dyn std::error::Error>> {
    let missing = unavailable_toolkits(|toolkit| {
        admission
            .iter()
            .find(|preflight| preflight.toolkit == toolkit)
            .map(|preflight| {
                if preflight.admitted() {
                    Ok(())
                } else {
                    Err(preflight.limitation.clone())
                }
            })
    });
    if !missing.is_empty() {
        let task = MixedApplicationTask {
            outcome: CampaignOutcome::Unavailable,
            reason: Some(
                missing
                    .iter()
                    .map(|(name, limitation)| {
                        format!("the {name} fixture cannot run: {limitation}")
                    })
                    .collect::<Vec<_>>()
                    .join("; "),
            ),
            unavailable_fixtures: missing.iter().map(|(name, _)| (*name).to_owned()).collect(),
            driver: DRIVER,
            steps: Vec::new(),
        };
        let evidence = missing
            .iter()
            .map(|(name, _)| format!("admission/toolkits/{name}/result.json"))
            .filter(|path| options.evidence_directory.join(path).is_file())
            .collect::<Vec<_>>();
        harness.evidence().write_json(RECORD, &task)?;
        let evidence = if evidence.is_empty() {
            vec![RECORD.to_owned()]
        } else {
            evidence
        };
        return Ok((cell(&task, evidence), task, true));
    }

    harness.evidence().create_directory(DIRECTORY)?;
    let mut fixtures = Vec::new();
    let mut steps = Vec::new();
    let result = launch_all(options, harness, &mut fixtures)
        .and_then(|()| run_steps(harness, &fixtures, &mut steps));
    let result = stop_after_failure(result, &mut harness.mcp);
    let mut errors: Vec<String> = failure(&result).into_iter().collect();
    let mut removed = true;
    for fixture in &mut fixtures {
        let pid = fixture.child.child.id();
        let ended = fixture.child.terminate_checked().and_then(|()| {
            if Path::new("/proc").join(pid.to_string()).exists() {
                return Err(std::io::Error::other("its process is still there"));
            }
            Ok(())
        });
        removed &= ended.is_ok();
        note_failure(
            &mut errors,
            &format!("ending the {} fixture", fixture.spec.name),
            ended,
        );
        harness.evidence().write_json(
            format!("{DIRECTORY}/{}-final-state.json", fixture.spec.name),
            &read_state(&fixture.paths.state),
        )?;
    }
    let (outcome, reason) = task_outcome(&steps, &errors);
    let task = MixedApplicationTask {
        outcome,
        reason,
        unavailable_fixtures: Vec::new(),
        driver: DRIVER,
        steps,
    };
    harness.evidence().write_json(RECORD, &task)?;
    let mut evidence = vec![RECORD.to_owned()];
    evidence.extend(
        task.steps
            .iter()
            .flat_map(|step| step.evidence.iter().cloned()),
    );
    evidence.extend(
        fixtures
            .iter()
            .map(|fixture| format!("{DIRECTORY}/{}-final-state.json", fixture.spec.name)),
    );
    Ok((cell(&task, evidence), task, removed))
}

const DRIVER: &str = "the campaign's scripted scenario through the installed MCP binding; the agent journeys judge an agent telling dispatch from completion";

struct RunningFixture {
    spec: FixtureSpec,
    seed: u64,
    paths: FixturePaths,
    child: ChildGuard,
    title: String,
    window_id: u64,
}

fn launch_all(
    options: &Options,
    harness: &RuntimeHarness,
    fixtures: &mut Vec<RunningFixture>,
) -> Result<(), Box<dyn std::error::Error>> {
    for (index, spec) in SPECS.into_iter().enumerate() {
        let seed = options.seed.wrapping_add(SEED_OFFSET + index as u64);
        let paths = fixture_paths(harness.scratch(), "mixed", spec.name)?;
        let child = launch_fixture(options, spec, seed, &paths, harness.evidence(), "mixed")?;
        // The fixture is held before it is waited on, so it is stopped
        // whatever happens next.
        fixtures.push(RunningFixture {
            spec,
            seed,
            paths,
            child,
            title: String::new(),
            window_id: 0,
        });
        let fixture = fixtures.last_mut().expect("just pushed");
        let ready = wait_for_fixture_state(&fixture.paths.state, |state| state.ready)
            .map_err(|error| format!("the {} fixture did not become ready: {error}", spec.name))?;
        // A fixture can report ready before Niri lists its window; focusing
        // it waits for the window to appear.
        focus_niri_window(&ready.descriptor.title)?;
        let (window_id, _) = fixture_window(&ready.descriptor.title)?;
        make_window_floating(window_id)?;
        fixture.title = ready.descriptor.title;
        fixture.window_id = window_id;
    }
    Ok(())
}

fn fixture(fixtures: &[RunningFixture], toolkit: FixtureToolkit) -> &RunningFixture {
    fixtures
        .iter()
        .find(|fixture| fixture.spec.toolkit == toolkit)
        .expect("every toolkit's fixture was launched")
}

fn run_steps(
    harness: &mut RuntimeHarness,
    fixtures: &[RunningFixture],
    steps: &mut Vec<StepRecord>,
) -> Result<(), Box<dyn std::error::Error>> {
    steps.push(accessibility_step(
        harness,
        fixture(fixtures, FixtureToolkit::Gtk),
    )?);
    let qt = fixture(fixtures, FixtureToolkit::Qt);
    let marker = format!("mixed-handoff-{:04x}", qt.seed & 0xffff);
    steps.push(copy_step(harness, qt, &marker)?);
    steps.push(paste_step(
        harness,
        fixture(fixtures, FixtureToolkit::Electron),
        &marker,
    )?);
    staleness_steps(harness, fixture(fixtures, FixtureToolkit::Xwayland), steps)?;
    Ok(())
}

fn accessibility_step(
    harness: &mut RuntimeHarness,
    gtk: &RunningFixture,
) -> Result<StepRecord, Box<dyn std::error::Error>> {
    let directory = harness.evidence().path().join(DIRECTORY);
    let observation = observe_window_with_accessibility(
        &mut harness.mcp,
        &gtk.window_id.to_string(),
        &gtk.title,
        &directory,
        "accessibility",
    )?;
    let (element, action) = accessibility_action(&observation, DELAYED_BUTTON)?;
    let request = json!({
        "observation_id": observation.id,
        "actions": [{
            "type": "accessibility",
            "element": element,
            "operation": {"type": "invoke", "action": action}
        }],
        "verification": []
    });
    let (dispatched, evidence) = act(harness, "accessibility", &request)?;
    let (effect_seen, state) = oracle(&gtk.paths.state, |state| {
        state.counters.delayed_completions >= 1 && state.phase == "complete"
    });
    let account = match &state {
        Some(state) => format!(
            "GTK phase {:?} with {} delayed completion(s)",
            state.phase, state.counters.delayed_completions
        ),
        None => "the GTK fixture's state could not be read".to_owned(),
    };
    Ok(record(
        Step::AccessibilityAction,
        &["gtk"],
        dispatched,
        effect_seen,
        account,
        evidence,
    ))
}

fn copy_step(
    harness: &mut RuntimeHarness,
    qt: &RunningFixture,
    marker: &str,
) -> Result<StepRecord, Box<dyn std::error::Error>> {
    let (observation, targets) = observe(harness, qt, "copy")?;
    let request = json!({
        "observation_id": observation,
        "actions": [
            {"type": "pointer_click", "position": point(targets), "button": "primary", "count": 1},
            {"type": "text", "text": marker, "route": "virtual_keyboard"},
            {"type": "key_chord", "keys": ["ctrl", "a"]},
            {"type": "key_chord", "keys": ["ctrl", "c"]}
        ],
        "verification": []
    });
    let (dispatched, evidence) = act(harness, "copy", &request)?;
    let digest = crate::digest::sha256_bytes(marker.as_bytes())?;
    let (effect_seen, state) = oracle(&qt.paths.state, |state| {
        state.counters.entry_clicks >= 1 && state.text_sha256.as_deref() == Some(digest.as_str())
    });
    let account = text_account("Qt", state.as_ref(), &digest);
    Ok(record(
        Step::VisualActionAndCopy,
        &["qt"],
        dispatched,
        effect_seen,
        account,
        evidence,
    ))
}

/// Pastes into Electron, whose entry has never been typed into, so the
/// copied text can only reach it through the clipboard Qt owns.
fn paste_step(
    harness: &mut RuntimeHarness,
    electron: &RunningFixture,
    marker: &str,
) -> Result<StepRecord, Box<dyn std::error::Error>> {
    let before = read_state(&electron.paths.state);
    if before
        .as_ref()
        .is_none_or(|state| state.text_sha256.is_some())
    {
        return Err("the Electron entry was not empty before the paste".into());
    }
    let (observation, targets) = observe(harness, electron, "paste")?;
    let request = json!({
        "observation_id": observation,
        "actions": [
            {"type": "pointer_click", "position": point(targets), "button": "primary", "count": 1},
            {"type": "key_chord", "keys": ["ctrl", "v"]}
        ],
        "verification": []
    });
    let (dispatched, evidence) = act(harness, "paste", &request)?;
    let digest = crate::digest::sha256_bytes(marker.as_bytes())?;
    let (effect_seen, state) = oracle(&electron.paths.state, |state| {
        state.text_sha256.as_deref() == Some(digest.as_str())
    });
    let account = text_account("Electron", state.as_ref(), &digest);
    Ok(record(
        Step::ClipboardHandOff,
        &["qt", "electron"],
        dispatched,
        effect_seen,
        account,
        evidence,
    ))
}

/// Observes the XWayland window, moves it, and cites the earlier
/// observation in an Act that Waldo must refuse; then observes again and
/// makes the same Act on the fresh observation.
fn staleness_steps(
    harness: &mut RuntimeHarness,
    xwayland: &RunningFixture,
    steps: &mut Vec<StepRecord>,
) -> Result<(), Box<dyn std::error::Error>> {
    let marker = format!("mixed-restored-{:04x}", xwayland.seed & 0xffff);
    fit_window(xwayland.window_id)?;
    let (observation, targets) = observe(harness, xwayland, "stale")?;
    move_window(xwayland.window_id)?;
    let actions = |targets: (f64, f64)| {
        json!([
            {"type": "pointer_click", "position": point(targets), "button": "primary", "count": 1},
            {"type": "text", "text": marker, "route": "virtual_keyboard"}
        ])
    };
    let before =
        read_state(&xwayland.paths.state).ok_or("the XWayland fixture's state is unreadable")?;
    let stale_request = json!({
        "observation_id": observation,
        "actions": actions(targets),
        "verification": []
    });
    let (dispatched, evidence) = act(harness, "stale", &stale_request)?;
    thread::sleep(REFUSAL_SETTLE);
    let after = read_state(&xwayland.paths.state).ok_or_else(|| {
        format!(
            "the XWayland fixture's state is unreadable after the Act on its moved window: \
             refused {:?}, {}",
            dispatched.refused,
            dispatched
                .failure
                .as_deref()
                .unwrap_or("Waldo reported no failure")
        )
    })?;
    steps.push(record_stale_act(
        harness.evidence(),
        dispatched,
        &before,
        &after,
        evidence,
    )?);

    let (observation, targets) = observe(harness, xwayland, "re-observed")?;
    let request = json!({
        "observation_id": observation,
        "actions": actions(targets),
        "verification": []
    });
    let (dispatched, evidence) = act(harness, "re-observed", &request)?;
    let digest = crate::digest::sha256_bytes(marker.as_bytes())?;
    let (effect_seen, state) = oracle(&xwayland.paths.state, |state| {
        state.counters.entry_clicks > before.counters.entry_clicks
            && state.text_sha256.as_deref() == Some(digest.as_str())
    });
    let account = text_account("XWayland", state.as_ref(), &digest);
    steps.push(record(
        Step::ReObservedAct,
        &["xwayland"],
        dispatched,
        effect_seen,
        account,
        evidence,
    ));
    Ok(())
}

fn record_stale_act(
    root: &waldo_verification::PrivateRoot,
    dispatched: Dispatched,
    before: &FixtureState,
    after: &FixtureState,
    mut evidence: Vec<String>,
) -> Result<StepRecord, Box<dyn std::error::Error>> {
    for (name, state) in [("before", before), ("after", after)] {
        let path = format!("{DIRECTORY}/stale-{name}-state.json");
        root.write_json(&path, state)?;
        evidence.push(path);
    }
    let reached = input_reached(before, after);
    let account = if reached {
        format!(
            "input reached the XWayland fixture: counters {:?}",
            after.counters
        )
    } else {
        "no click, key or text reached the XWayland fixture".to_owned()
    };
    Ok(record(
        Step::StaleActRefused,
        &["xwayland"],
        dispatched,
        reached,
        account,
        evidence,
    ))
}

/// Whether a button or key transition, an entry click, or text reached
/// the fixture. Motion alone can accompany the window's repositioning.
fn input_reached(before: &FixtureState, after: &FixtureState) -> bool {
    let (b, a) = (&before.counters, &after.counters);
    a.pointer_presses != b.pointer_presses
        || a.pointer_releases != b.pointer_releases
        || a.entry_clicks != b.entry_clicks
        || a.key_presses != b.key_presses
        || a.key_releases != b.key_releases
        || a.text_changes != b.text_changes
        || after.text_sha256 != before.text_sha256
}

fn record(
    step: Step,
    fixtures: &[&'static str],
    dispatched: Dispatched,
    effect_seen: bool,
    account: String,
    evidence: Vec<String>,
) -> StepRecord {
    let completed = Completed {
        effect_seen,
        account,
    };
    StepRecord {
        step,
        fixtures: fixtures.to_vec(),
        passed: step_passed(step, &dispatched, &completed),
        dispatched,
        completed,
        evidence,
    }
}

fn text_account(name: &str, state: Option<&FixtureState>, expected: &str) -> String {
    match state {
        Some(state) if state.text_sha256.as_deref() == Some(expected) => format!(
            "the {name} entry holds the expected text after {} entry click(s)",
            state.counters.entry_clicks
        ),
        Some(state) => format!(
            "the {name} entry holds {} character(s) that are not the expected text, after {} entry click(s)",
            state.text_length, state.counters.entry_clicks
        ),
        None => format!("the {name} fixture's state could not be read"),
    }
}

/// Plans the fixture's entry from a fresh observation of its window, and
/// returns the observation's id and the entry's place.
fn observe(
    harness: &mut RuntimeHarness,
    fixture: &RunningFixture,
    label: &str,
) -> Result<(u64, (f64, f64)), Box<dyn std::error::Error>> {
    let directory = harness
        .evidence()
        .create_directory(format!("{DIRECTORY}/{label}"))?;
    let (observation, targets) = observe_targets(
        harness,
        fixture.window_id,
        &fixture.title,
        &directory,
        fixture.seed,
        &fixture.paths,
    )?;
    Ok((observation.id, targets.entry))
}

/// Sends one Act and retains its request and response, the response's
/// image replaced by its digest.
fn act(
    harness: &mut RuntimeHarness,
    label: &str,
    request: &Value,
) -> Result<(Dispatched, Vec<String>), Box<dyn std::error::Error>> {
    let request_path = format!("{DIRECTORY}/{label}-request.json");
    harness.evidence().write_json(&request_path, request)?;
    let response = harness
        .mcp
        .call_with_timeout(
            "tools/call",
            json!({"name": "act", "arguments": request}),
            Duration::from_secs(45),
        )?
        .ok_or_else(|| format!("the {label} Act exceeded the 45-second campaign limit"))?;
    let response_path = retain_act_response(harness.evidence().path(), label, &response)?;
    Ok((
        Dispatched::from_response(&response, &request["actions"]),
        vec![request_path, response_path],
    ))
}

fn retain_act_response(
    root: &Path,
    label: &str,
    response: &Value,
) -> Result<String, Box<dyn std::error::Error>> {
    let response_path = format!("{DIRECTORY}/{label}-response.json");
    write_redacted_response(root.join(&response_path), response)?;
    if tool_succeeded(response, "acted") {
        parse_observation(
            response,
            &root.join(DIRECTORY),
            &format!("{label}-act-result"),
        )?;
    }
    Ok(response_path)
}

/// Waits for the fixture to show `predicate`, returning whether it did and
/// the last state read either way.
fn oracle(path: &Path, predicate: impl Fn(&FixtureState) -> bool) -> (bool, Option<FixtureState>) {
    match wait_for_fixture_state(path, predicate) {
        Ok(state) => (true, Some(state)),
        Err(_) => (false, read_state(path)),
    }
}

fn read_state(path: &Path) -> Option<FixtureState> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// A window's tile as Niri places it: its position and size, in the
/// workspace view's logical pixels.
type Tile = ((f64, f64), (f64, f64));

/// Where Niri places a window's tile, while it has a place.
fn window_tile(window_id: u64) -> Result<Option<Tile>, Box<dyn std::error::Error>> {
    let mut socket = Socket::connect()?;
    let Response::Windows(windows) = socket.send(Request::Windows)?? else {
        return Err("Niri returned an unexpected response to Windows".into());
    };
    Ok(windows
        .iter()
        .find(|window| window.id == window_id)
        .and_then(|window| {
            window
                .layout
                .tile_pos_in_workspace_view
                .map(|position| (position, window.layout.tile_size))
        }))
}

/// Shrinks the floating window to three quarters of the output each way
/// and places it in the middle, so that it can be moved and still lie wholly on the
/// output, where Waldo can capture it: an X11 window can open filling
/// the output.
fn fit_window(window_id: u64) -> Result<(), Box<dyn std::error::Error>> {
    let mut socket = Socket::connect()?;
    let Response::FocusedOutput(Some(output)) = socket.send(Request::FocusedOutput)?? else {
        return Err("Niri reported no focused output".into());
    };
    let logical = output
        .logical
        .ok_or("the focused output has no logical size")?;
    let output_size = (f64::from(logical.width), f64::from(logical.height));
    for action in [
        NiriAction::SetWindowWidth {
            id: Some(window_id),
            change: SizeChange::SetProportion(75.0),
        },
        NiriAction::SetWindowHeight {
            id: Some(window_id),
            change: SizeChange::SetProportion(75.0),
        },
    ] {
        niri_action(action)?;
    }
    // The window is placed once Niri has resized it, since a place taken
    // from the old size would leave it where it was.
    let deadline = Instant::now() + Duration::from_secs(5);
    let size = loop {
        let tile = window_tile(window_id)?;
        if let Some((_, size)) =
            tile.filter(|(_, size)| size.0 < output_size.0 && size.1 < output_size.1)
        {
            break size;
        }
        if Instant::now() >= deadline {
            return Err(
                format!("Niri did not resize the XWayland fixture window: tile {tile:?}").into(),
            );
        }
        thread::sleep(Duration::from_millis(25));
    };
    niri_action(NiriAction::MoveFloatingWindow {
        id: Some(window_id),
        x: PositionChange::SetFixed(((output_size.0 - size.0) / 2.0).floor()),
        y: PositionChange::SetFixed(((output_size.1 - size.1) / 2.0).floor()),
    })?;
    let margin = 48.0;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let fits = window_tile(window_id)?.is_some_and(|((x, y), (width, height))| {
            x >= margin
                && y >= 0.0
                && x + width + margin <= output_size.0
                && y + height <= output_size.1
        });
        if fits {
            thread::sleep(Duration::from_millis(200));
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "the XWayland fixture window did not fit inside the output with a {margin}-pixel margin: tile {:?}",
                window_tile(window_id)?
            )
            .into());
        }
        thread::sleep(Duration::from_millis(25));
    }
}

fn niri_action(action: NiriAction) -> Result<(), Box<dyn std::error::Error>> {
    let mut socket = Socket::connect()?;
    match socket.send(Request::Action(action))?? {
        Response::Handled => Ok(()),
        _ => Err("Niri did not acknowledge an action on the XWayland fixture window".into()),
    }
}

/// Moves the floating window 48 logical pixels left, or right where it
/// lies nearer the left edge, and waits until Niri places it there.
fn move_window(window_id: u64) -> Result<(), Box<dyn std::error::Error>> {
    let position = || -> Result<Option<(f64, f64)>, Box<dyn std::error::Error>> {
        Ok(window_tile(window_id)?.map(|(position, _)| position))
    };
    let start = position()?.ok_or("Niri gives the XWayland fixture window no position")?;
    let delta = if start.0 >= 48.0 { -48.0 } else { 48.0 };
    niri_action(NiriAction::MoveFloatingWindow {
        id: Some(window_id),
        x: PositionChange::AdjustFixed(delta),
        y: PositionChange::AdjustFixed(0.0),
    })?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if position()?.is_some_and(|now| (now.0 - start.0).abs() >= 24.0) {
            // Let the move settle before the stale Act is sent.
            thread::sleep(Duration::from_millis(200));
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err("Niri did not move the XWayland fixture window".into());
        }
        thread::sleep(Duration::from_millis(25));
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use serde_json::{Value, json};
    use waldo_verification::{CampaignOutcome, FixtureState, FixtureToolkit, PrivateRoot};

    use super::{
        Dispatched, STEPS, Step, StepRecord, record, record_stale_act, retain_act_response,
        task_outcome, unavailable_toolkits,
    };

    fn actions(count: usize) -> Value {
        vec![json!({"type": "text"}); count].into()
    }

    fn acted_response(actions: usize) -> Value {
        let receipts: Vec<_> = (0..actions)
            .map(|index| json!({"index": index, "status": "executed"}))
            .collect();
        json!({"result": {"structuredContent": {"type": "acted", "result": {
            "stop_reason": "completed", "receipts": receipts, "application_outcome": "inconclusive"
        }}}})
    }

    fn refused(code: &str) -> Dispatched {
        Dispatched::from_response(
            &json!({"result": {"isError": true, "structuredContent": {
                "type": "error", "error": {"code": code}
            }}}),
            &actions(2),
        )
    }

    fn step(step: Step, dispatched: Dispatched, effect_seen: bool) -> StepRecord {
        record(
            step,
            &[],
            dispatched,
            effect_seen,
            String::new(),
            Vec::new(),
        )
    }

    #[test]
    fn a_receipt_without_the_fixture_s_effect_is_dispatch_not_completion() {
        let dispatched = Dispatched::from_response(&acted_response(2), &actions(2));
        assert!(step(Step::ClipboardHandOff, dispatched.clone(), true).passed);
        let incomplete = step(Step::ClipboardHandOff, dispatched, false);
        assert!(!incomplete.passed);
        let (outcome, reason) = task_outcome(&[incomplete], &["stopped".to_owned()]);
        assert_eq!(outcome, CampaignOutcome::Failed);
        // An error after a step that failed hides neither.
        let reason = reason.unwrap();
        assert!(
            reason.contains("dispatched but did not complete"),
            "{reason}"
        );
        assert!(reason.ends_with("; stopped"), "{reason}");
    }

    #[test]
    fn every_failed_step_is_named_with_the_action_that_failed_and_why() {
        let mut response = acted_response(2);
        response["result"]["isError"] = json!(true);
        let result = &mut response["result"]["structuredContent"]["result"];
        result["stop_reason"] = json!("execution_failed");
        result["receipts"][1] = json!({"index": 1, "status": "failed", "error": {
            "code": "unsupported_capability", "message": "no keyboard"
        }});
        let stopped = Dispatched::from_response(&response, &actions(2));
        let unseen = Dispatched::from_response(&acted_response(2), &actions(2));
        let (outcome, reason) = task_outcome(
            &[
                step(Step::VisualActionAndCopy, stopped, false),
                step(Step::ClipboardHandOff, unseen, false),
            ],
            &["ending the qt fixture failed: still running".to_owned()],
        );
        assert_eq!(outcome, CampaignOutcome::Failed);
        let reason = reason.unwrap();
        for expected in [
            "action 2 (text) was failed (unsupported_capability: no keyboard)",
            "ClipboardHandOff was dispatched but did not complete",
            "ending the qt fixture failed",
        ] {
            assert!(reason.contains(expected), "{reason}");
        }
    }

    #[test]
    fn a_fixture_effect_needs_a_complete_act_without_a_completion_claim() {
        for (field, value) in [
            ("stop_reason", json!("capture_failed")),
            ("application_outcome", json!("completed")),
            ("application_outcome", Value::Null),
        ] {
            let mut response = acted_response(2);
            response["result"]["structuredContent"]["result"][field] = value;
            let dispatched = Dispatched::from_response(&response, &actions(2));
            assert!(!step(Step::VisualActionAndCopy, dispatched, true).passed);
        }

        let mut response = acted_response(2);
        response["result"]["isError"] = json!(true);
        let dispatched = Dispatched::from_response(&response, &actions(2));
        assert!(!step(Step::VisualActionAndCopy, dispatched, true).passed);

        let mut response = acted_response(2);
        response["result"]["structuredContent"]["result"]["receipts"][1]["status"] =
            json!("not_attempted");
        let dispatched = Dispatched::from_response(&response, &actions(2));
        assert!(!step(Step::VisualActionAndCopy, dispatched, true).passed);
    }

    #[test]
    fn the_stale_act_records_both_states_and_fails_when_the_fixture_received_input() {
        let root = PrivateRoot::create_scratch("mixed-stale-test").unwrap();
        let before: FixtureState = serde_json::from_value(json!({
            "descriptor": {
                "schema_version": waldo_verification::CONFORMANCE_SCHEMA_VERSION,
                "fixture_version": "test",
                "toolkit": "xwayland",
                "display_route": "xwayland",
                "seed": 0,
                "title": "test",
                "capabilities": {
                    "pointer": true, "keyboard": true, "text": true, "scroll": true,
                    "drag": true, "delayed_state": false, "final_consumer_log": true
                }
            },
            "runtime_backend": "xcb", "recorded_at_unix_ns": 0, "sequence": 0,
            "ready": true, "phase": "ready", "text_length": 0,
            "counters": waldo_verification::FixtureCounters::default()
        }))
        .unwrap();
        let build = |code, after: &FixtureState| {
            record_stale_act(&root, refused(code), &before, after, Vec::new()).unwrap()
        };
        assert!(build("geometry_changed", &before).passed);
        assert!(!build("focus_changed", &before).passed);

        for change in [
            |state: &mut FixtureState| state.counters.pointer_presses += 1,
            |state: &mut FixtureState| state.counters.pointer_releases += 1,
            |state: &mut FixtureState| state.counters.key_presses += 1,
            |state: &mut FixtureState| state.counters.key_releases += 1,
        ] {
            let mut after = before.clone();
            change(&mut after);
            let record = build("geometry_changed", &after);
            assert!(!record.passed, "{:?}", after.counters);
            assert_eq!(record.evidence.len(), 2);
            for (path, state) in record.evidence.iter().zip([&before, &after]) {
                let saved = fs::read(root.path().join(path)).unwrap();
                assert_eq!(
                    &serde_json::from_slice::<FixtureState>(&saved).unwrap(),
                    state
                );
            }
        }
    }

    #[test]
    fn a_successful_act_with_no_usable_image_fails_and_its_reply_is_linked() {
        use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};

        use super::{DIRECTORY, MixedApplicationTask, cell};

        let root = PrivateRoot::create_scratch("mixed-unusable-image").unwrap();
        root.create_directory(DIRECTORY).unwrap();
        let mut png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgba8(2, 1)
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        // Everything but the image is as it should be.
        let mut response = acted_response(2);
        response["result"]["structuredContent"]["result"]["observation"] = json!({
            "id": 2, "source": {"type": "output", "output_id": "TEST-1"}, "accessibility": [],
            "coordinates": {
                "source_pixels": {"width": 2, "height": 1},
                "model_image_pixels": {"width": 2, "height": 1},
                "logical_bounds": {"origin": {"x": 0.0, "y": 0.0}, "width": 2.0, "height": 1.0}
            }
        });
        let image = |data: &str| json!([{"type": "image", "mimeType": "image/png", "data": data}]);
        response["result"]["content"] = image(&BASE64.encode(png.into_inner()));
        retain_act_response(root.path(), "usable", &response).unwrap();

        for (label, content) in [("missing", json!([])), ("corrupt", image("YWJj"))] {
            response["result"]["content"] = content;
            assert!(retain_act_response(root.path(), label, &response).is_err());
        }
        let mut task = MixedApplicationTask::of_outcome(CampaignOutcome::Failed);
        task.reason = Some("the image was unusable".to_owned());
        let coverage = crate::final_campaign::finish_coverage(
            root.path(),
            vec![cell(&task, Vec::new())],
            waldo_protocol::SCHEMA_MAJOR_VERSION,
        )
        .unwrap();
        assert_eq!(
            coverage.cells[0].evidence,
            [
                "mixed-application/corrupt-response.json",
                "mixed-application/missing-response.json",
                "mixed-application/usable-response.json"
            ]
        );
    }

    #[test]
    fn a_failed_act_keeps_the_reply_and_redacts_even_an_unparseable_image() {
        let root = PrivateRoot::create_scratch("mixed-response-test").unwrap();
        for (label, data, expected_digest) in [
            (
                "partial",
                "YWJj",
                json!("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"),
            ),
            ("malformed", "malformed-image!", Value::Null),
        ] {
            let mut response = acted_response(2);
            response["result"]["isError"] = json!(true);
            response["result"]["structuredContent"]["result"]["stop_reason"] =
                json!("execution_failed");
            response["result"]["content"] =
                json!([{"type": "image", "mimeType": "image/png", "data": data}]);
            let file = retain_act_response(root.path(), label, &response).unwrap();
            let saved: Value =
                serde_json::from_slice(&fs::read(root.path().join(file)).unwrap()).unwrap();
            assert_eq!(
                saved["result"]["structuredContent"],
                response["result"]["structuredContent"]
            );
            let image = &saved["result"]["content"][0];
            assert!(image.get("data").is_none());
            assert_eq!(image["payload_retained"], false);
            assert_eq!(image["sha256"], expected_digest);
        }
    }

    #[test]
    fn the_task_passes_only_when_every_step_ran_and_passed() {
        let all = |stale: Dispatched| {
            STEPS
                .iter()
                .map(|&kind| match kind {
                    Step::StaleActRefused => step(kind, stale.clone(), false),
                    _ => step(
                        kind,
                        Dispatched::from_response(&acted_response(1), &actions(1)),
                        true,
                    ),
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            task_outcome(&all(refused("geometry_changed")), &[]),
            (CampaignOutcome::Passed, None)
        );
        assert_eq!(
            task_outcome(
                &all(Dispatched::from_response(&acted_response(2), &actions(2))),
                &[]
            )
            .0,
            CampaignOutcome::Failed
        );
        assert_eq!(
            task_outcome(&all(refused("geometry_changed"))[..4], &[]).0,
            CampaignOutcome::Failed
        );
        assert_eq!(
            task_outcome(
                &all(refused("geometry_changed")),
                &["fixture lost".to_owned()]
            ),
            (CampaignOutcome::Failed, Some("fixture lost".to_owned()))
        );
    }

    #[test]
    fn every_fixture_that_could_not_run_is_named() {
        let missing = unavailable_toolkits(|toolkit| match toolkit {
            FixtureToolkit::Gtk => Some(Ok(())),
            FixtureToolkit::Qt => Some(Err(Some("PySide6 is not installed".to_owned()))),
            FixtureToolkit::Electron => None,
            FixtureToolkit::Xwayland => Some(Err(None)),
        });
        let names: Vec<_> = missing.iter().map(|(name, _)| *name).collect();
        assert_eq!(names, ["qt", "electron", "xwayland"]);
        assert_eq!(missing[0].1, "PySide6 is not installed");
        assert_eq!(missing[1].1, "no admission result");
        assert!(unavailable_toolkits(|_| Some(Ok(()))).is_empty());
    }
}
