//! How long a paste's text stays on offer for the application it is for.
//!
//! An application asks for the text when it comes to the paste chord. One that
//! asks after the earlier clipboard was put back is given that instead, which
//! can be something private of the person's. So the text stays until that
//! application has taken it, or has had its time.
//!
//! Any program can read the offer, and a clipboard history program reads each
//! one at once, so a read shows nothing until it is known whose it is. The
//! compositor doesn't say. A program that reads makes a pipe and holds the end
//! it reads from, and the kernel shows which pipes a process holds.

use std::{
    fs,
    os::fd::AsFd,
    path::{Path, PathBuf},
    sync::{
        Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

/// How long after its chord an application has to ask for a paste.
const TIME_TO_ASK: Duration = Duration::from_secs(5);

/// How far a paste has come.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PasteProgress {
    /// Some program has read the text, whichever it was.
    pub read: bool,
    /// Nothing more is owed to the application: it has taken the text or has
    /// had its time to, or the text is no longer on offer.
    pub over: bool,
}

/// What is known of the application's side of one paste.
#[derive(Debug, Default)]
pub(crate) struct PasteWait {
    /// The process whose reads are the application's own.
    application: Option<u32>,
    /// When the chord was sent, or was about to be.
    chord: Mutex<Option<Instant>>,
    taken: AtomicBool,
}

impl PasteWait {
    pub(crate) fn new(application: Option<u32>) -> Self {
        Self {
            application,
            ..Self::default()
        }
    }

    /// Starts the application's time, or starts it again.
    pub(crate) fn start(&self) {
        *self.chord.lock().unwrap_or_else(PoisonError::into_inner) = Some(Instant::now());
    }

    pub(crate) fn record_taken(&self) {
        self.taken.store(true, Ordering::Release);
    }

    /// Whether the application has taken the text or has had its time. A
    /// paste whose chord never went out owes it none.
    pub(crate) fn is_over(&self) -> bool {
        self.taken.load(Ordering::Acquire)
            || self
                .chord
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_none_or(|chord| chord.elapsed() >= TIME_TO_ASK)
    }

    /// Whether the read that `writer` serves is the application's answer to
    /// the chord. A read from before the chord is not, as the application may
    /// itself look at whatever is copied.
    pub(crate) fn is_for_application(&self, writer: impl AsFd) -> bool {
        !self.is_over()
            && self
                .application
                .is_some_and(|process| holds_pipe(Path::new("/proc"), process, writer))
    }
}

/// Whether `process` has the pipe open that `writer` is an end of. Where that
/// can't be seen the answer is no, as it is for a socket.
fn holds_pipe(proc_root: &Path, process: u32, writer: impl AsFd) -> bool {
    let Ok(status) = nix::sys::stat::fstat(writer) else {
        return false;
    };
    let pipe = PathBuf::from(format!("pipe:[{}]", status.st_ino));
    let Ok(open) = fs::read_dir(proc_root.join(process.to_string()).join("fd")) else {
        return false;
    };
    open.flatten()
        .any(|descriptor| fs::read_link(descriptor.path()).is_ok_and(|target| target == pipe))
}

#[cfg(test)]
mod tests {
    use std::{
        process::{Command, Stdio},
        time::{Duration, Instant},
    };

    use super::{PasteWait, TIME_TO_ASK};

    fn sent(ago: Duration, application: Option<u32>) -> PasteWait {
        let wait = PasteWait::new(application);
        *wait.chord.lock().unwrap() = Instant::now().checked_sub(ago);
        wait
    }

    #[test]
    fn the_wait_lasts_until_the_application_takes_the_text_or_has_had_its_time() {
        assert!(PasteWait::new(None).is_over(), "no chord was sent");
        let wait = sent(TIME_TO_ASK / 2, None);
        assert!(!wait.is_over());
        wait.record_taken();
        assert!(wait.is_over());

        let wait = sent(TIME_TO_ASK, None);
        assert!(wait.is_over());
        wait.start();
        assert!(!wait.is_over(), "the time runs from when the chord went");
    }

    #[test]
    fn only_a_read_by_the_applications_process_after_the_chord_is_its_own() {
        let mut other = Command::new("cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let theirs = other.stdin.take().unwrap();
        let (_reader, ours) = std::io::pipe().unwrap();
        let this = Some(std::process::id());

        let wait = sent(Duration::ZERO, Some(other.id()));
        assert!(wait.is_for_application(&theirs));
        assert!(!wait.is_for_application(&ours));
        assert!(sent(Duration::ZERO, this).is_for_application(&ours));
        assert!(!sent(Duration::ZERO, None).is_for_application(&ours));
        assert!(!PasteWait::new(this).is_for_application(&ours));

        drop(theirs);
        other.wait().unwrap();
        assert!(!wait.is_for_application(&ours), "the process has gone");
    }
}
