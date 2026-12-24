//! Keeps the operator's clipboard while a circuit uses it, and gives it back.
//!
//! Whatever restores a Wayland clipboard has to go on serving it, and what a
//! thread serves ends with its process. The clipboard is therefore kept by a
//! process of its own, which outlives the verifier until something else is
//! copied. It also gives the clipboard back by itself where the verifier ends
//! without having asked.

use std::{
    io::{self, BufRead, BufReader, Write},
    os::unix::process::CommandExt,
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use waldo_clipboard::{ClipboardExecutor, ClipboardSnapshot};
use waldo_endpoints::DesktopEndpoints;

/// The hidden subcommand the holding process runs.
const SUBCOMMAND: &str = "hold-clipboard";
const RESTORE: &str = "restore";
const FINISH: &str = "finish";

/// Longer than the clipboard's own limits, so a compositor that stopped
/// answering is reported by them and not as a holder that did not answer.
const REPLY_LIMIT: Duration = Duration::from_secs(20);

/// Answers the capture, numbered 0, and then each restoration in turn, so a
/// late answer is never taken for the one after it.
#[derive(Debug, Deserialize, Serialize)]
struct Reply {
    request: u64,
    error: Option<String>,
}

/// The verifier's side of the process holding the clipboard.
#[derive(Debug)]
pub(crate) struct ClipboardHolder {
    process: Child,
    /// Closed by dropping it, which has the process give the clipboard back.
    input: ChildStdin,
    replies: mpsc::Receiver<Reply>,
    requests: u64,
    finished: bool,
}

impl ClipboardHolder {
    /// Starts the holding process and returns once it has the clipboard.
    pub(crate) fn start() -> Result<Self, Box<dyn std::error::Error>> {
        Self::spawn(Command::new(std::env::current_exe()?).arg(SUBCOMMAND))
    }

    fn spawn(command: &mut Command) -> Result<Self, Box<dyn std::error::Error>> {
        // A group of its own keeps a terminal's interrupt from it, and no
        // output or directory of the verifier's is held open after its end.
        let mut process = command
            .current_dir("/")
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let input = process
            .stdin
            .take()
            .ok_or("the clipboard's holder did not expose standard input")?;
        let output = process
            .stdout
            .take()
            .ok_or("the clipboard's holder did not expose standard output")?;
        let (sender, replies) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(output).lines().map_while(Result::ok) {
                let Ok(reply) = serde_json::from_str(&line) else {
                    return;
                };
                if sender.send(reply).is_err() {
                    return;
                }
            }
        });
        let mut holder = Self {
            process,
            input,
            replies,
            requests: 0,
            finished: false,
        };
        holder
            .answer()
            .map_err(|error| format!("capture clipboard recovery: {error}"))?;
        Ok(holder)
    }

    /// Puts the clipboard back as it was found. The process keeps it, so it
    /// can be asked for again.
    pub(crate) fn restore(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        self.requests += 1;
        self.ask(RESTORE)
            .and_then(|()| self.answer())
            .map_err(|error| format!("restore clipboard recovery: {error}").into())
    }

    /// Leaves the restored clipboard with the process, which serves it until
    /// something else is copied and then ends.
    pub(crate) fn finish(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        if self.finished {
            return Ok(());
        }
        if let Some(status) = self.process.try_wait()? {
            return Err(format!("the clipboard's holder ended early: {status}").into());
        }
        self.ask(FINISH)?;
        self.finished = true;
        Ok(())
    }

    /// Restores and leaves the clipboard, unless that has been done.
    pub(crate) fn give_back(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        if self.finished {
            return Ok(());
        }
        self.restore()?;
        self.finish()
    }

    fn ask(&mut self, request: &str) -> Result<(), Box<dyn std::error::Error>> {
        writeln!(self.input, "{request}")?;
        Ok(self.input.flush()?)
    }

    fn answer(&self) -> Result<(), Box<dyn std::error::Error>> {
        let deadline = Instant::now() + REPLY_LIMIT;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match self.replies.recv_timeout(remaining) {
                Ok(reply) if reply.request < self.requests => {}
                Ok(reply) => return reply.error.map_or(Ok(()), |error| Err(error.into())),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    return Err(format!(
                        "the clipboard's holder did not answer within {} seconds",
                        REPLY_LIMIT.as_secs()
                    )
                    .into());
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err("the clipboard's holder ended without answering".into());
                }
            }
        }
    }
}

/// The holding process: captures the clipboard, then restores it whenever it
/// is asked to, and serves what it restored last until that is replaced or
/// the compositor goes.
pub(crate) fn hold() -> Result<(), Box<dyn std::error::Error>> {
    let endpoints = DesktopEndpoints::from_process_environment();
    let captured = capture(&endpoints);
    let mut output = io::stdout();
    // A verifier that has already gone has not touched the clipboard.
    reply(
        &mut output,
        &Reply {
            request: 0,
            error: captured.as_ref().err().cloned(),
        },
    )?;
    let snapshot = captured?;
    let mut serving = None;
    let restored = serve_requests(io::stdin().lock(), output, || {
        serving = Some(restore(&endpoints, &snapshot)?);
        Ok(())
    });
    while serving.as_ref().is_some_and(ClipboardExecutor::is_serving) {
        thread::sleep(Duration::from_millis(200));
    }
    Ok(restored?)
}

fn capture(endpoints: &DesktopEndpoints) -> Result<ClipboardSnapshot, String> {
    ClipboardExecutor::initialise(endpoints)
        .and_then(|executor| executor.snapshot())
        .map_err(|error| error.message)
}

/// Restores through an executor of its own: one whose restoration failed
/// refuses the next, though the compositor may take it.
fn restore(
    endpoints: &DesktopEndpoints,
    snapshot: &ClipboardSnapshot,
) -> Result<ClipboardExecutor, String> {
    let executor = ClipboardExecutor::initialise(endpoints).map_err(|error| error.message)?;
    executor
        .restore_temporary(snapshot.clone())
        .map_err(|error| error.message)?;
    Ok(executor)
}

/// Answers each request until told to finish. Where the requests end in any
/// other way the verifier has gone, and the clipboard is given back for it.
fn serve_requests(
    input: impl BufRead,
    mut output: impl Write,
    mut restore: impl FnMut() -> Result<(), String>,
) -> Result<(), String> {
    let mut requests = 0;
    for line in input.lines() {
        match line.as_deref() {
            Ok(RESTORE) => {
                requests += 1;
                let answer = Reply {
                    request: requests,
                    error: restore().err(),
                };
                if reply(&mut output, &answer).is_err() {
                    break;
                }
            }
            Ok(FINISH) => return Ok(()),
            Ok(_) | Err(_) => break,
        }
    }
    restore()
}

fn reply(output: &mut impl Write, reply: &Reply) -> io::Result<()> {
    serde_json::to_writer(&mut *output, reply)?;
    output.write_all(b"\n")?;
    output.flush()
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    /// Runs the holder's side over `requests`, its first `failures`
    /// restorations failing, and returns the answers and how often it
    /// restored.
    fn served(requests: &str, failures: u32) -> (Vec<Reply>, u32) {
        let restorations = Cell::new(0);
        let mut output = Vec::new();
        let _ = serve_requests(requests.as_bytes(), &mut output, || {
            restorations.set(restorations.get() + 1);
            if restorations.get() <= failures {
                Err("the compositor did not answer".into())
            } else {
                Ok(())
            }
        });
        let replies = output
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
            .map(|line| serde_json::from_slice(line).unwrap())
            .collect();
        (replies, restorations.get())
    }

    #[test]
    fn a_failed_restoration_is_reported_and_the_next_one_can_succeed() {
        let (replies, restorations) = served("restore\nrestore\nfinish\n", 1);
        assert_eq!(restorations, 2);
        assert_eq!(replies[0].request, 1);
        assert_eq!(
            replies[0].error.as_deref(),
            Some("the compositor did not answer")
        );
        assert_eq!(replies[1].request, 2);
        assert_eq!(replies[1].error, None);
    }

    #[test]
    fn a_verifier_that_goes_without_finishing_has_its_clipboard_given_back() {
        assert_eq!(served("", 0).1, 1);
        assert_eq!(served("restore\n", 0).1, 2);
        assert_eq!(served("restore\nfinish\n", 0).1, 1);
    }

    fn scripted(script: &str) -> Result<ClipboardHolder, Box<dyn std::error::Error>> {
        ClipboardHolder::spawn(Command::new("sh").args(["-c", script]))
    }

    #[test]
    fn a_clipboard_that_could_not_be_captured_stops_the_circuit() {
        let error = scripted(r#"echo '{"request":0,"error":"no clipboard protocol"}'"#)
            .unwrap_err()
            .to_string();
        assert_eq!(error, "capture clipboard recovery: no clipboard protocol");
    }

    #[test]
    fn a_late_answer_is_not_taken_for_the_next_one() {
        let mut holder = scripted(
            r#"echo '{"request":0,"error":null}'
            read -r _
            echo '{"request":0,"error":"stale"}'
            echo '{"request":1,"error":null}'
            read -r _"#,
        )
        .unwrap();
        holder.give_back().unwrap();
        // Nothing is left to ask once the clipboard has been given back.
        holder.give_back().unwrap();
        assert!(holder.process.wait().unwrap().success());
    }

    #[test]
    fn a_holder_that_ended_has_not_given_the_clipboard_back() {
        let mut holder = scripted(r#"echo '{"request":0,"error":null}'"#).unwrap();
        holder.process.wait().unwrap();
        assert!(holder.give_back().is_err());
        assert!(holder.finish().is_err());
    }
}
