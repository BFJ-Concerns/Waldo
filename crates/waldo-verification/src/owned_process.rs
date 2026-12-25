//! The processes the verifier starts. Each is ended, with whatever it
//! started in turn, whatever became of the check it served.

use std::{
    collections::BTreeMap,
    fs, io,
    io::Read,
    os::unix::process::CommandExt,
    process::{Child, Command, Output, Stdio},
    sync::{Mutex, MutexGuard, PoisonError},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use nix::{
    errno::Errno,
    sys::signal::{Signal, kill, killpg},
    unistd::Pid,
};

/// How long a killed process group may take to leave the process table.
const GROUP_EXIT_LIMIT: Duration = Duration::from_secs(2);

/// How long a process asked to end may take over it. A controller gives back
/// each desktop it drives and ends its private ones first.
const REQUESTED_EXIT_LIMIT: Duration = Duration::from_secs(20);

/// How a group is ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Ending {
    /// Killed at once.
    Killed,
    /// Its leader is asked to end first, and has something to give back.
    Asked,
}

/// The groups still owned, for [`end_groups`].
static GROUPS: Mutex<Groups> = Mutex::new(Groups {
    owned: BTreeMap::new(),
    interrupted: false,
});

struct Groups {
    owned: BTreeMap<i32, Ending>,
    /// Set once the verifier is ending on a signal and may start no more.
    interrupted: bool,
}

fn groups() -> MutexGuard<'static, Groups> {
    GROUPS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A child process that does not outlive its guard.
#[derive(Debug)]
pub(crate) struct ChildGuard {
    pub(crate) child: Child,
    /// The process group the child leads, where it has one of its own.
    group: Option<i32>,
    ending: Ending,
}

impl ChildGuard {
    /// Owns one process, in the verifier's own process group.
    pub(crate) fn spawn(command: &mut Command) -> io::Result<Self> {
        Ok(Self {
            child: command.spawn()?,
            group: None,
            ending: Ending::Killed,
        })
    }

    /// Owns a process and every process it starts, through a process group
    /// of its own. A fixture's launcher can leave the window to a
    /// descendant, which ending the launcher alone would leave open.
    pub(crate) fn spawn_group(command: &mut Command) -> io::Result<Self> {
        Self::spawn_group_ending(command, Ending::Killed)
    }

    /// Like [`Self::spawn_group`], for a leader that is asked to end, so that
    /// it can give back what it holds. It is killed only where it does not.
    pub(crate) fn spawn_group_asked_to_end(command: &mut Command) -> io::Result<Self> {
        Self::spawn_group_ending(command, Ending::Asked)
    }

    fn spawn_group_ending(command: &mut Command, ending: Ending) -> io::Result<Self> {
        // Held across the start, so a signal finds the process either owned
        // or never started.
        let mut groups = groups();
        if groups.interrupted {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "the verifier was interrupted",
            ));
        }
        let child = command.process_group(0).spawn()?;
        let group = i32::try_from(child.id()).map_err(io::Error::other)?;
        groups.owned.insert(group, ending);
        Ok(Self {
            child,
            group: Some(group),
            ending,
        })
    }

    /// Ends the process, and its group where it leads one. Succeeds only
    /// once nothing it covers is still running, and only where a process that
    /// is asked to end did so by itself and without a failure. One that had
    /// ended already is judged by how it ended all the same.
    pub(crate) fn terminate_checked(&mut self) -> io::Result<()> {
        let mut status = self.child.try_wait()?;
        let mut refused = false;
        if status.is_none() && self.ending == Ending::Asked {
            ask_to_end(self.child.id() as i32)?;
            let deadline = Instant::now() + REQUESTED_EXIT_LIMIT;
            while status.is_none() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
                status = self.child.try_wait()?;
            }
            refused = status.is_none();
        }
        // The group is signalled even where its leader has gone, since what
        // the leader started may not have.
        match self.group {
            Some(group) => kill_group(group)?,
            None if status.is_none() => self.child.kill()?,
            None => {}
        }
        let status = match status {
            Some(status) => status,
            None => self.child.wait()?,
        };
        if let Some(group) = self.group {
            wait_for_empty_group(group)?;
            self.group = None;
            groups().owned.remove(&group);
        }
        if refused {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "it was killed, having not ended within {} seconds of being asked to",
                    REQUESTED_EXIT_LIMIT.as_secs()
                ),
            ));
        }
        if self.ending == Ending::Asked && !status.success() {
            return Err(io::Error::other(format!(
                "it ended with a failure: {status}"
            )));
        }
        Ok(())
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.terminate_checked();
    }
}

/// Ends every process group still owned and lets no other start. A terminal's
/// interrupt reaches only the verifier's own group, so its signal handler
/// calls this. The leaders to be asked go first, while the fixtures and the
/// desktop they give things back to are still there.
pub(crate) fn end_groups() {
    let owned = {
        let mut groups = groups();
        groups.interrupted = true;
        groups.owned.clone()
    };
    let asked: Vec<i32> = owned
        .iter()
        .filter(|(_, ending)| **ending == Ending::Asked)
        .map(|(group, _)| *group)
        .collect();
    for leader in &asked {
        let _ = ask_to_end(*leader);
    }
    let deadline = Instant::now() + REQUESTED_EXIT_LIMIT;
    while Instant::now() < deadline
        && asked
            .iter()
            .any(|leader| process_stat(*leader).is_some_and(|stat| !stat.exited))
    {
        thread::sleep(Duration::from_millis(10));
    }
    // Those a guard has seen end meanwhile are gone from the list, and their
    // numbers may be another's by now.
    for group in groups().owned.keys() {
        let _ = kill_group(*group);
    }
}

/// Whether the verifier is ending on a signal.
pub(crate) fn interrupted() -> bool {
    groups().interrupted
}

fn ask_to_end(process: i32) -> io::Result<()> {
    match kill(Pid::from_raw(process), Signal::SIGTERM) {
        Ok(()) | Err(Errno::ESRCH) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn kill_group(group: i32) -> io::Result<()> {
    match killpg(Pid::from_raw(group), Signal::SIGKILL) {
        // Every member had already gone.
        Ok(()) | Err(Errno::ESRCH) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn wait_for_empty_group(group: i32) -> io::Result<()> {
    let deadline = Instant::now() + GROUP_EXIT_LIMIT;
    loop {
        let members = running_members(group)?;
        if members.is_empty() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other(format!(
                "processes {members:?}, started by process {group}, are still running"
            )));
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn running_members(group: i32) -> io::Result<Vec<i32>> {
    let mut members = Vec::new();
    for entry in fs::read_dir("/proc")? {
        let name = entry?.file_name();
        let Some(pid) = name.to_str().and_then(|name| name.parse().ok()) else {
            continue;
        };
        if process_stat(pid).is_some_and(|stat| stat.group == group && !stat.exited) {
            members.push(pid);
        }
    }
    Ok(members)
}

/// What `/proc` says of one process.
pub(crate) struct ProcessStat {
    pub(crate) parent: i32,
    group: i32,
    /// The process has exited and waits only to be reaped.
    exited: bool,
}

/// `None` where the process has gone or cannot be read.
pub(crate) fn process_stat(pid: i32) -> Option<ProcessStat> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The command name in parentheses may hold spaces; the state, parent
    // and group follow its closing parenthesis.
    let mut fields = stat.rsplit_once(')')?.1.split_whitespace();
    let state = fields.next()?;
    Some(ProcessStat {
        parent: fields.next()?.parse().ok()?,
        group: fields.next()?.parse().ok()?,
        exited: matches!(state, "Z" | "X"),
    })
}

/// Runs `command` to its end and returns what it wrote, or ends it and
/// fails with [`io::ErrorKind::TimedOut`] once `limit` has passed.
pub(crate) fn output_within(command: &mut Command, limit: Duration) -> io::Result<Output> {
    let deadline = Instant::now() + limit;
    let mut process = ChildGuard::spawn(
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped()),
    )?;
    let missing = || io::Error::other("the process did not expose its output");
    let stdout = read_in_background(process.child.stdout.take().ok_or_else(missing)?);
    let stderr = read_in_background(process.child.stderr.take().ok_or_else(missing)?);
    let status = loop {
        if let Some(status) = process.child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            process.terminate_checked()?;
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("no answer within {} ms", limit.as_millis()),
            ));
        }
        thread::sleep(Duration::from_millis(5));
    };
    Ok(Output {
        status,
        stdout: read_to_end(stdout)?,
        stderr: read_to_end(stderr)?,
    })
}

/// Drains a pipe while its writer runs, so a full pipe cannot stall it.
fn read_in_background(mut pipe: impl Read + Send + 'static) -> JoinHandle<io::Result<Vec<u8>>> {
    thread::spawn(move || {
        let mut bytes = Vec::new();
        pipe.read_to_end(&mut bytes)?;
        Ok(bytes)
    })
}

fn read_to_end(reader: JoinHandle<io::Result<Vec<u8>>>) -> io::Result<Vec<u8>> {
    reader
        .join()
        .map_err(|_| io::Error::other("reading the process's output panicked"))?
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader};

    use super::*;

    #[test]
    fn terminating_a_launcher_ends_the_descendant_it_left_behind() {
        for launcher_exits_first in [true, false] {
            let script = if launcher_exits_first {
                "sleep 30 >/dev/null & echo $!"
            } else {
                "sleep 30 >/dev/null & echo $!; wait"
            };
            let mut guard = ChildGuard::spawn_group(
                Command::new("sh")
                    .args(["-c", script])
                    .stdout(Stdio::piped()),
            )
            .unwrap();
            let mut line = String::new();
            BufReader::new(guard.child.stdout.take().unwrap())
                .read_line(&mut line)
                .unwrap();
            let descendant: i32 = line.trim().parse().unwrap();
            if launcher_exits_first {
                guard.child.wait().unwrap();
            }
            assert!(process_stat(descendant).is_some_and(|stat| !stat.exited));

            guard.terminate_checked().unwrap();

            assert!(process_stat(descendant).is_none_or(|stat| stat.exited));
        }
    }

    /// Starts a leader that is asked to end, and gives the line it prints first.
    fn asked_to_end(script: &str) -> (ChildGuard, String) {
        let mut guard = ChildGuard::spawn_group_asked_to_end(
            Command::new("sh")
                .args(["-c", script])
                .stdout(Stdio::piped()),
        )
        .unwrap();
        let mut line = String::new();
        BufReader::new(guard.child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        (guard, line)
    }

    #[test]
    fn a_process_asked_to_end_is_judged_by_how_it_ended() {
        let waiting = "echo ready; while :; do sleep 0.01; done";
        asked_to_end(&format!("trap 'exit 0' TERM; {waiting}"))
            .0
            .terminate_checked()
            .unwrap();

        for (script, told) in [
            (format!("trap 'exit 3' TERM; {waiting}"), "exit status: 3"),
            (format!("trap 'kill -ABRT $$' TERM; {waiting}"), "signal: 6"),
        ] {
            let error = asked_to_end(&script).0.terminate_checked().unwrap_err();
            assert!(error.to_string().contains(told), "{error}");
        }
    }

    #[test]
    fn a_process_that_failed_before_it_was_asked_fails_and_leaves_nothing_running() {
        let (mut guard, line) = asked_to_end("sleep 30 >/dev/null & echo $!; exit 4");
        let descendant: i32 = line.trim().parse().unwrap();
        guard.child.wait().unwrap();

        let error = guard.terminate_checked().unwrap_err();

        assert!(error.to_string().contains("exit status: 4"), "{error}");
        assert!(process_stat(descendant).is_none_or(|stat| stat.exited));
    }

    #[test]
    fn a_command_that_does_not_answer_is_ended_at_its_limit() {
        let started = Instant::now();
        let error =
            output_within(Command::new("sleep").arg("30"), Duration::from_millis(100)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn output_larger_than_a_pipe_is_read_whole() {
        let output = output_within(
            Command::new("sh").args(["-c", "head -c 300000 /dev/zero; echo problem >&2; exit 3"]),
            Duration::from_secs(20),
        )
        .unwrap();
        assert_eq!(output.stdout.len(), 300_000);
        assert_eq!(output.stderr, b"problem\n");
        assert_eq!(output.status.code(), Some(3));
    }
}
