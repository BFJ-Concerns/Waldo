use std::{
    fs,
    io::{self, Read},
    os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt},
    path::Path,
    process::Child,
    thread,
    time::{Duration, Instant, SystemTime},
};

use nix::{
    libc,
    sys::{
        signal::{Signal, kill},
        wait::{Id, WaitPidFlag, WaitStatus, waitid},
    },
    unistd::{Pid, geteuid},
};

#[derive(Debug)]
pub(super) struct Compositor {
    child: Child,
    started: SystemTime,
}

impl Compositor {
    pub(super) fn new(child: Child, started: SystemTime) -> Self {
        Self { child, started }
    }

    fn pid(&self) -> Pid {
        Pid::from_raw(self.child.id() as libc::pid_t)
    }

    /// Keep the PID reserved until its X11 locks have been dealt with.
    pub(super) fn exit_status(&self) -> io::Result<Option<String>> {
        let status = waitid(
            Id::Pid(self.pid()),
            WaitPidFlag::WEXITED | WaitPidFlag::WNOHANG | WaitPidFlag::WNOWAIT,
        )?;
        Ok(match status {
            WaitStatus::StillAlive => None,
            WaitStatus::Exited(_, code) => Some(format!("process exited with status {code}")),
            WaitStatus::Signaled(_, signal, _) => Some(format!("process ended with {signal}")),
            _ => unreachable!("waitid requested exit events only"),
        })
    }

    pub(super) fn request_stop(&self) {
        // Xvfb must still be running. Losing the connection can make
        // Xlib exit the process before Niri drops its X11 listeners.
        if !matches!(self.exit_status(), Ok(None)) || kill(self.pid(), Signal::SIGTERM).is_err() {
            return;
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && matches!(self.exit_status(), Ok(None)) {
            thread::sleep(Duration::from_millis(25));
        }
    }

    /// Ends the compositor if it still runs and reaps it, first removing
    /// the X11 files it left. `scope_stopped` says the desktop's scope was
    /// stopped, which should already have ended it and all it started.
    pub(super) fn finish(&mut self, scope_stopped: bool) -> io::Result<()> {
        self.finish_in(Path::new("/tmp"), scope_stopped)
    }

    fn finish_in(&mut self, x11_root: &Path, scope_stopped: bool) -> io::Result<()> {
        let running = match self.exit_status() {
            Ok(status) => status.is_none(),
            Err(error) => {
                // Without its status the PID cannot be held for the
                // cleanup, so the files stay.
                let _ = self.child.kill();
                let _ = self.child.wait();
                return Err(error);
            }
        };
        if running {
            let _ = self.child.kill();
        }
        let cleanup = waitid(
            Id::Pid(self.pid()),
            WaitPidFlag::WEXITED | WaitPidFlag::WNOWAIT,
        )
        .map_err(io::Error::from)
        .and_then(|_| {
            let all_ended = scope_stopped && !running;
            remove_x11_files(x11_root, self.pid(), self.started, all_ended)
        });
        let cleanup = if running && scope_stopped {
            let error =
                io::Error::other("the compositor was still running after its scope stopped");
            Err(match cleanup {
                Ok(()) => error,
                Err(cleanup) => io::Error::other(format!("{error}; {cleanup}")),
            })
        } else {
            cleanup
        };
        let reaped = self.child.wait().map(|_| ());
        cleanup.and(reaped)
    }
}

/// Removes each lock naming the compositor, which must have exited and not
/// been reaped, with the socket beside it. `all_ended` says nothing the
/// compositor started is left either, so a socket still bound is another
/// server's: an Xvfb that picks its own display goes by the socket and
/// ignores the lock. That socket stays and only the lock goes.
fn remove_x11_files(root: &Path, pid: Pid, started: SystemTime, all_ended: bool) -> io::Result<()> {
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(display) = name
            .to_str()
            .and_then(|name| name.strip_prefix(".X")?.strip_suffix("-lock"))
            .filter(|display| !display.is_empty() && display.bytes().all(|b| b.is_ascii_digit()))
        else {
            continue;
        };
        if !owns_lock(&entry.path(), pid, started)? {
            continue;
        }

        // X servers reserve the number through the lock before binding
        // the socket. Xorg also checks the PID in an existing lock and
        // can reclaim it once that PID is gone. Leave Niri unreaped and
        // remove the socket first so neither rule lets another X server
        // acquire this display during cleanup.
        let socket = root.join(".X11-unix").join(format!("X{display}"));
        if socket_is_bound(&socket)? {
            if all_ended {
                remove_if_present(&entry.path())?;
                continue;
            }
            return Err(io::Error::other("the private X11 socket is still bound"));
        }
        match socket.symlink_metadata() {
            Ok(info) if info.file_type().is_socket() && info.uid() == geteuid().as_raw() => {
                remove_if_present(&socket)?;
            }
            Ok(_) => {
                return Err(io::Error::other(
                    "unexpected file at the private X11 socket",
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(error),
        }
        remove_if_present(&entry.path())?;
    }
    Ok(())
}

fn socket_is_bound(path: &Path) -> io::Result<bool> {
    // Inspect the kernel table without connecting to (and potentially
    // activating) a listener outside this desktop.
    let sockets = fs::read("/proc/net/unix")?;
    let path = path.as_os_str().as_encoded_bytes();
    let abstract_path = [b"@", path].concat();
    Ok(sockets.split(|&byte| byte == b'\n').any(|mut line| {
        // The first seven columns describe the socket. The optional
        // eighth is its pathname or its @-prefixed abstract name.
        for _ in 0..7 {
            let Some(end) = line.iter().position(|&byte| byte == b' ') else {
                return false;
            };
            line = line[end..].trim_ascii_start();
        }
        line == path || line == abstract_path
    }))
}

fn owns_lock(path: &Path, pid: Pid, started: SystemTime) -> io::Result<bool> {
    let info = match path.symlink_metadata() {
        Ok(info) => info,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    if !info.is_file() || info.uid() != geteuid().as_raw() || info.modified()? < started {
        return Ok(false);
    }
    let lock = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(lock) => lock,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) if error.raw_os_error() == Some(libc::ELOOP) => return Ok(false),
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => return Ok(false),
        Err(error) => return Err(error),
    };
    let opened = lock.metadata()?;
    if (info.dev(), info.ino()) != (opened.dev(), opened.ino()) {
        return Ok(false);
    }
    // Niri writes an eleven-byte ASCII field. Bound the read in case a
    // foreign entry under /tmp contains something else.
    let mut owner = Vec::new();
    lock.take(12).read_to_end(&mut owner)?;
    Ok(owner == format!("{:>10}\n", pid.as_raw()).as_bytes())
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

#[cfg(test)]
mod tests {
    use std::{os::unix::net::UnixListener, process::Command, time::UNIX_EPOCH};

    use nix::sys::stat::{Mode, SFlag, mknod};

    use super::*;

    fn stale_socket(path: &Path) {
        // A socket node without a listener models a departed X server. A
        // listener opened here could be inherited by a concurrent fork.
        mknod(path, SFlag::S_IFSOCK, Mode::S_IRUSR | Mode::S_IWUSR, 0).unwrap();
    }

    #[test]
    fn finishing_a_running_compositor_ends_it_and_releases_its_display() {
        let root = nix::unistd::mkdtemp(&std::env::temp_dir().join("wxf-XXXXXX")).unwrap();
        let sockets = root.join(".X11-unix");
        fs::create_dir(&sockets).unwrap();
        let leave = |compositor: &Compositor, display: u32| {
            let lock = root.join(format!(".X{display}-lock"));
            let socket = sockets.join(format!("X{display}"));
            fs::write(&lock, format!("{:>10}\n", compositor.pid().as_raw())).unwrap();
            stale_socket(&socket);
            [lock, socket]
        };

        // A failed supervisor stopped nothing: the controller ends Niri
        // itself and still gives its display back.
        let mut after_failure =
            Compositor::new(Command::new("sleep").arg("30").spawn().unwrap(), UNIX_EPOCH);
        let failure_files = leave(&after_failure, 4);
        let after_failure = after_failure.finish_in(&root, false);
        let failure_left = failure_files.map(|path| path.exists());

        // A stopped scope should have ended it, which is reported, but its
        // display is given back all the same.
        let mut outliving =
            Compositor::new(Command::new("sleep").arg("30").spawn().unwrap(), UNIX_EPOCH);
        let outliving_files = leave(&outliving, 5);
        let outliving = outliving.finish_in(&root, true);
        let outliving_left = outliving_files.map(|path| path.exists());

        fs::remove_dir_all(root).unwrap();
        after_failure.unwrap();
        assert_eq!(failure_left, [false, false]);
        let error = outliving.unwrap_err().to_string();
        assert!(
            error.contains("still running after its scope stopped"),
            "{error}"
        );
        assert_eq!(outliving_left, [false, false]);
    }

    #[test]
    fn cleanup_releases_the_dead_compositors_display_and_preserves_a_live_display() {
        let root = nix::unistd::mkdtemp(&std::env::temp_dir().join("wxc-XXXXXX")).unwrap();
        let sockets = root.join(".X11-unix");
        fs::create_dir(&sockets).unwrap();

        let child = Command::new("sh").args(["-c", "exit 0"]).spawn().unwrap();
        let mut compositor = Compositor::new(child, UNIX_EPOCH);
        let pid = compositor.pid();
        waitid(Id::Pid(pid), WaitPidFlag::WEXITED | WaitPidFlag::WNOWAIT).unwrap();
        let own_lock = root.join(".X2-lock");
        let own_socket = sockets.join("X2");
        fs::write(&own_lock, format!("{:>10}\n", pid.as_raw())).unwrap();
        stale_socket(&own_socket);

        let live_lock = root.join(".X3-lock");
        let live_socket = sockets.join("X3");
        fs::write(&live_lock, format!("{:>10}\n", std::process::id())).unwrap();
        let _live = UnixListener::bind(&live_socket).unwrap();

        let cutoff = fs::metadata(&own_lock).unwrap().modified().unwrap() + Duration::from_secs(1);
        assert!(!owns_lock(&own_lock, pid, cutoff).unwrap());

        remove_x11_files(&root, pid, UNIX_EPOCH, false).unwrap();
        assert!(!own_lock.exists());
        assert!(!own_socket.exists());
        assert!(live_lock.exists());
        assert!(live_socket.exists());

        // What the compositor started may still hold its socket, so the
        // display stays taken until all of that is known to have ended.
        fs::write(&own_lock, format!("{:>10}\n", pid.as_raw())).unwrap();
        let _occupied_socket = UnixListener::bind(&own_socket).unwrap();
        let error = remove_x11_files(&root, pid, UNIX_EPOCH, false).unwrap_err();
        assert_eq!(error.to_string(), "the private X11 socket is still bound");
        assert!(own_lock.exists());
        assert!(own_socket.exists());

        // Then the listener is another server's, and only the lock goes.
        compositor.finish_in(&root, true).unwrap();
        assert!(!own_lock.exists());
        assert!(own_socket.exists());
        assert!(live_lock.exists());
        assert!(live_socket.exists());

        fs::remove_dir_all(root).unwrap();
    }
}
