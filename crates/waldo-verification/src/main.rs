use std::{
    fs,
    path::{Path, PathBuf},
};

use clap::{Parser, Subcommand};
use waldo_verification::{
    BoundaryTargets, FixtureRect, RunRecord, TargetGrid, capture_niri_topology,
};

mod clipboard_holder;
mod clipboard_outside_in;
mod digest;
mod final_campaign;
mod fixture_poll;
mod mixed_application;
mod outside_in;
mod owned_process;
mod private_json;
#[cfg(test)]
#[path = "tests/scripted_peer.rs"]
mod scripted_peer;
mod toolkit_fixtures;
mod toolkit_preflight;

/// Largest accepted seed. Seeds reach the Electron fixture as JavaScript
/// numbers, exact only up to 2^53 - 1, after the campaign adds per-circuit
/// offsets of up to 0x2000.
const MAX_SEED: u64 = (1 << 53) - 1 - 0x2000;
#[derive(Debug, Parser)]
#[command(about = "Prepare and validate deterministic Waldo verification evidence")]
struct Arguments {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Validate a run record and its evidence files (paths relative to the record).
    ValidateRecord { input: PathBuf },
    /// Emit a reproducible target grid for an independent fixture.
    TargetGrid {
        #[arg(long)]
        x: u32,
        #[arg(long)]
        y: u32,
        #[arg(long)]
        width: u32,
        #[arg(long)]
        height: u32,
        #[arg(long)]
        columns: u32,
        #[arg(long)]
        rows: u32,
        #[arg(long, value_parser = clap::value_parser!(u64).range(..=MAX_SEED))]
        seed: u64,
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// Emit deterministic in-bounds corner, edge, and centre targets.
    BoundaryTargets {
        #[arg(long)]
        x: u32,
        #[arg(long)]
        y: u32,
        #[arg(long)]
        width: u32,
        #[arg(long)]
        height: u32,
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// Capture a serial-free topology oracle directly from Niri IPC.
    NiriTopology {
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// Exercise real Waldo binaries against disposable application-level oracles.
    OutsideIn {
        evidence_directory: PathBuf,
        #[arg(long)]
        waldod: PathBuf,
        #[arg(long)]
        mcp: PathBuf,
        #[arg(long)]
        fixture: PathBuf,
        #[arg(long, default_value = "python3")]
        python: PathBuf,
        #[arg(long, default_value_t = 0x9c2e, value_parser = clap::value_parser!(u64).range(..=MAX_SEED))]
        seed: u64,
    },
    /// Exercise accessibility actions against a deterministic GTK accessibility oracle.
    AccessibilityOutsideIn {
        evidence_directory: PathBuf,
        #[arg(long)]
        waldod: PathBuf,
        #[arg(long)]
        mcp: PathBuf,
        #[arg(long)]
        fixture: PathBuf,
        #[arg(long, default_value = "python3")]
        python: PathBuf,
        #[arg(long, default_value_t = 0xa3c7, value_parser = clap::value_parser!(u64).range(..=MAX_SEED))]
        seed: u64,
    },
    /// Exercise clipboard offer, preservation, and final-consumer certainty.
    ClipboardOutsideIn {
        evidence_directory: PathBuf,
        #[arg(long)]
        waldod: PathBuf,
        #[arg(long)]
        mcp: PathBuf,
        #[arg(long)]
        fixture: PathBuf,
        #[arg(long, default_value = "python3")]
        python: PathBuf,
        #[arg(long, default_value_t = 0xc8e5, value_parser = clap::value_parser!(u64).range(..=MAX_SEED))]
        seed: u64,
    },
    /// Hold the clipboard for a circuit and give it back; run by the verifier itself.
    #[command(hide = true)]
    HoldClipboard,
    /// Preflight equivalent toolkit fixtures and emit provisional matrix admission evidence.
    ToolkitPreflight {
        evidence_directory: PathBuf,
        #[arg(long)]
        fixture_directory: PathBuf,
        #[arg(long, default_value = "python3")]
        python: PathBuf,
        #[arg(long, default_value = "electron")]
        electron: PathBuf,
        #[arg(long, default_value_t = 0xd35c, value_parser = clap::value_parser!(u64).range(..=MAX_SEED))]
        seed: u64,
        #[arg(long)]
        probe_only: bool,
    },
    /// Run the complete exact-binary, final-consumer desktop conformance campaign.
    FinalCampaign {
        evidence_directory: PathBuf,
        #[arg(long)]
        waldod: PathBuf,
        #[arg(long)]
        mcp: PathBuf,
        #[arg(long)]
        cli: PathBuf,
        #[arg(long)]
        fixture_directory: PathBuf,
        #[arg(long)]
        corpus_directory: PathBuf,
        #[arg(long)]
        plugin_manifest: PathBuf,
        #[arg(long, default_value = "python3")]
        python: PathBuf,
        #[arg(long, default_value = "electron")]
        electron: PathBuf,
        #[arg(long, default_value_t = 0xf17a, value_parser = clap::value_parser!(u64).range(..=MAX_SEED))]
        seed: u64,
        /// Where the evidence will be once the command has ended, for the
        /// verdict to name when something moves it afterwards.
        #[arg(long)]
        reported_evidence_directory: Option<PathBuf>,
        /// Skip migrated legacy circuits for a non-acceptance diagnostic run.
        #[arg(long)]
        skip_legacy: bool,
    },
}

/// Tells the signal handler that an interrupted run has unwound.
static RUN_ENDED: tokio::sync::Notify = tokio::sync::Notify::const_new();

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tokio::spawn(end_when_signalled());
    let result = run();
    if owned_process::interrupted() {
        // The handler gives the signal's own status once all has ended.
        RUN_ENDED.notify_one();
        std::future::pending::<()>().await;
    }
    result
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    match Arguments::parse().command {
        Command::ValidateRecord { input } => {
            let record: RunRecord = serde_json::from_slice(&fs::read(&input)?)?;
            record.validate()?;
            verify_record_evidence(&input, &record)?;
            println!("valid run record: {}", record.run_id);
        }
        Command::TargetGrid {
            x,
            y,
            width,
            height,
            columns,
            rows,
            seed,
            output,
        } => {
            let grid = TargetGrid::generate(
                FixtureRect {
                    x,
                    y,
                    width,
                    height,
                },
                columns,
                rows,
                seed,
            )?;
            emit_json(&grid, output)?;
        }
        Command::BoundaryTargets {
            x,
            y,
            width,
            height,
            output,
        } => {
            let targets = BoundaryTargets::generate(FixtureRect {
                x,
                y,
                width,
                height,
            })?;
            emit_json(&targets, output)?;
        }
        Command::NiriTopology { output } => {
            emit_json(&capture_niri_topology()?, output)?;
        }
        Command::OutsideIn {
            evidence_directory,
            waldod,
            mcp,
            fixture,
            python,
            seed,
        } => {
            let summary = outside_in::run(outside_in::Options {
                evidence_directory,
                waldod,
                mcp,
                fixture,
                python,
                seed,
            })?;
            emit_json(&summary, None)?;
            require_accepted(summary.failures())?;
        }
        Command::AccessibilityOutsideIn {
            evidence_directory,
            waldod,
            mcp,
            fixture,
            python,
            seed,
        } => {
            let summary = outside_in::run_accessibility(outside_in::Options {
                evidence_directory,
                waldod,
                mcp,
                fixture,
                python,
                seed,
            })?;
            emit_json(&summary, None)?;
            require_accepted(summary.failures())?;
        }
        Command::ClipboardOutsideIn {
            evidence_directory,
            waldod,
            mcp,
            fixture,
            python,
            seed,
        } => {
            let summary = clipboard_outside_in::run(outside_in::Options {
                evidence_directory,
                waldod,
                mcp,
                fixture,
                python,
                seed,
            })?;
            emit_json(&summary, None)?;
            require_accepted(summary.failures())?;
        }
        Command::HoldClipboard => clipboard_holder::hold()?,
        Command::ToolkitPreflight {
            evidence_directory,
            fixture_directory,
            python,
            electron,
            seed,
            probe_only,
        } => {
            let summary = toolkit_preflight::run(toolkit_preflight::Options {
                evidence_directory,
                fixture_directory,
                python,
                electron,
                seed,
                probe_only,
                within_campaign: false,
            })?;
            emit_json(&summary, None)?;
            require_accepted(summary.cleanup_failures())?;
        }
        Command::FinalCampaign {
            evidence_directory,
            waldod,
            mcp,
            cli,
            fixture_directory,
            corpus_directory,
            plugin_manifest,
            python,
            electron,
            seed,
            reported_evidence_directory,
            skip_legacy,
        } => {
            let summary = final_campaign::run(final_campaign::Options {
                evidence_directory: evidence_directory.clone(),
                waldod,
                mcp,
                cli,
                fixture_directory,
                corpus_directory,
                plugin_manifest,
                python,
                electron,
                seed,
                skip_legacy,
            })?;
            // The whole summary is in summary.json; the command ends with
            // the verdict a person reads.
            let reported = reported_evidence_directory.unwrap_or(evidence_directory);
            print!("{}", summary.verdict(&reported));
            summary.conclusion()?;
        }
    }
    Ok(())
}

/// How long the run may take to unwind once a signal has ended everything it
/// was speaking to. It removes its private directories on the way out.
const UNWIND_LIMIT: std::time::Duration = std::time::Duration::from_secs(5);

/// Ends the controller and then the fixtures before a signal ends the
/// verifier. They run in process groups of their own, which a terminal's
/// interrupt does not reach.
async fn end_when_signalled() {
    use tokio::signal::unix::{SignalKind, signal};

    let (Ok(mut interrupt), Ok(mut terminate)) = (
        signal(SignalKind::interrupt()),
        signal(SignalKind::terminate()),
    ) else {
        return;
    };
    let status = tokio::select! {
        _ = interrupt.recv() => 130,
        _ = terminate.recv() => 143,
    };
    owned_process::end_groups();
    let _ = tokio::time::timeout(UNWIND_LIMIT, RUN_ENDED.notified()).await;
    std::process::exit(status);
}

fn verify_record_evidence(
    input: &Path,
    record: &RunRecord,
) -> Result<(), Box<dyn std::error::Error>> {
    let directory = input.parent().unwrap_or_else(|| Path::new("."));
    for artifact in &record.evidence {
        let path = directory.join(&artifact.location);
        let context = || format!("evidence {} at {}", artifact.id, path.display());
        if !fs::metadata(&path)
            .map_err(|error| format!("{}: {error}", context()))?
            .is_file()
        {
            return Err(format!("{} is not a regular file", context()).into());
        }
        let file = fs::File::open(&path).map_err(|error| format!("{}: {error}", context()))?;
        if let Some(expected) = &artifact.digest {
            let actual = digest::sha256_open_file(file)
                .map_err(|error| format!("{}: {error}", context()))?;
            if !actual.eq_ignore_ascii_case(&expected.value) {
                return Err(format!(
                    "{} has SHA-256 {actual}, expected {}",
                    context(),
                    expected.value
                )
                .into());
            }
        }
    }
    Ok(())
}

fn emit_json(
    value: &impl serde::Serialize,
    output: Option<PathBuf>,
) -> Result<(), Box<dyn std::error::Error>> {
    if let Some(output) = output {
        private_json::write(output, value)?;
    } else {
        let mut json = serde_json::to_vec_pretty(value)?;
        json.push(b'\n');
        print!("{}", String::from_utf8(json)?);
    }
    Ok(())
}

#[cfg(test)]
#[path = "tests/electron_defaults.rs"]
mod electron_defaults;

/// Fails the command, after its summary is printed, when any check in it
/// did not pass.
fn require_accepted(failures: Vec<String>) -> Result<(), Box<dyn std::error::Error>> {
    if failures.is_empty() {
        Ok(())
    } else {
        Err(format!("checks not passed: {}", failures.join("; ")).into())
    }
}
