use std::{
    ffi::OsStr,
    fs::{self, File},
    io::{self, Read, Write},
    os::fd::AsFd,
    os::unix::fs::{DirBuilderExt, FileTypeExt},
    path::{Component, Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, ExitStatus, Output, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use crate::{
    DesktopSpec, FOREIGN_DESKTOP_VARIABLES, StartError, USER_DIRECTORY_OVERRIDES,
    compositor::Compositor, display,
};
use nix::{
    errno::Errno,
    poll::{PollFd, PollFlags, poll},
};
use waldo_endpoints::DesktopEndpoints;
use waldo_niri::{InspectionError, read_output_geometry};
use zbus::blocking::{Proxy, connection::Builder as BusBuilder};

/// The nested compositor's configuration: no hotkey overlay over the first
/// frame, and each new window takes the whole output, with no gaps.
const NIRI_CONFIG: &str = "\
hotkey-overlay {
    skip-at-startup
}
layout {
    gaps 0
    default-column-width {
        proportion 1.0
    }
}
";
const START_TIMEOUT: Duration = Duration::from_secs(10);
// Registration, compositor shutdown and the manager's StopUnit can all
// be in flight when the controller closes the supervisor's pipe.
const SUPERVISOR_STOP_TIMEOUT: Duration = Duration::from_secs(22);
/// The process a start names when the private session bus gave no
/// answering accessibility bus.
pub(super) const ACCESSIBILITY_BUS: &str = "accessibility bus";
static NEXT_SCOPE: AtomicU64 = AtomicU64::new(1);

#[derive(Debug)]
pub(super) struct Runtime {
    directory: PathBuf,
    scope: String,
    scope_group: Option<PathBuf>,
    compositor: Option<Compositor>,
    bus: Option<Child>,
    supervisor: Option<(Child, ChildStdin)>,
    /// The `PATH` the user manager's tools are found on, where a test
    /// stands in for one of them.
    #[cfg(test)]
    manager_path: Option<std::ffi::OsString>,
}

impl Runtime {
    pub(super) fn start(spec: &DesktopSpec) -> Result<(Self, DesktopEndpoints), StartError> {
        let mut runtime = Self::new(spec.directory.clone());
        let endpoints = runtime.start_processes(spec)?;
        Ok((runtime, endpoints))
    }

    fn new(directory: PathBuf) -> Self {
        Self {
            directory,
            scope: format!("waldo-desktop-{}.scope", runtime_identifier()),
            scope_group: None,
            compositor: None,
            bus: None,
            supervisor: None,
            #[cfg(test)]
            manager_path: None,
        }
    }

    fn manager_command(&self, program: &str) -> Command {
        #[cfg(test)]
        if let Some(path) = &self.manager_path {
            let mut command = manager_command(program);
            command.env("PATH", path);
            return command;
        }
        manager_command(program)
    }

    fn start_scope(
        &mut self,
        program: &str,
        arguments: impl IntoIterator<Item = impl AsRef<OsStr>>,
    ) -> Result<(), StartError> {
        let mut supervisor = self.manager_command("systemd-run");
        supervisor
            .args([
                "--user",
                "--scope",
                "--quiet",
                "--unit",
                &self.scope.replace(".scope", "-supervisor.scope"),
                "sh",
                "-c",
                include_str!("supervise.sh"),
                "waldo-desktop-supervisor",
            ])
            .arg(&self.directory)
            .arg(&self.scope)
            .arg(program)
            .args(arguments);
        // systemd-run needs the user's runtime directory to reach its
        // manager. The scope's first process needs no desktop connection.
        for name in ["WAYLAND_DISPLAY", "NIRI_SOCKET"]
            .into_iter()
            .chain(FOREIGN_DESKTOP_VARIABLES.iter().copied())
        {
            supervisor.env_remove(name);
        }
        self.supervisor = Some(spawn_ready_supervisor(
            &mut supervisor,
            &self.directory,
            START_TIMEOUT,
        )?);
        fs::create_dir(self.directory.join("home"))
            .map_err(|error| process_error("runtime directory", error))?;
        Ok(())
    }

    fn start_scope_process(&mut self) -> Result<(), StartError> {
        self.tell_supervisor("start\n")?;
        let record = self.wait_for("desktop supervisor", |runtime, _| {
            if !runtime.directory.join("scope-ready").is_file() {
                return Ok(None);
            }
            fs::read_to_string(runtime.directory.join("scope-group"))
                .map(Some)
                .map_err(|error| process_error("desktop supervisor", error))
        })?;
        let group = Path::new(record.trim_end());
        if group.is_absolute()
            && group.file_name() == Some(OsStr::new(&self.scope))
            && group
                .components()
                .all(|component| matches!(component, Component::RootDir | Component::Normal(_)))
        {
            self.scope_group =
                Some(Path::new("/sys/fs/cgroup").join(group.strip_prefix("/").unwrap()));
        }
        Ok(())
    }

    /// The supervisor stops the compositor it was told of before the rest of
    /// the desktop when the controller dies, and removes the X11 files it
    /// left.
    fn tell_supervisor(&mut self, message: &str) -> Result<(), StartError> {
        self.supervisor
            .as_mut()
            .unwrap()
            .1
            .write_all(message.as_bytes())
            .map_err(|error| process_error("desktop supervisor", error))
    }

    fn start_processes(&mut self, spec: &DesktopSpec) -> Result<DesktopEndpoints, StartError> {
        let authority = self.directory.join("Xauthority");
        let display_file = self.directory.join("scope-output");
        let geometry = format!("{}x{}x24", spec.output_width, spec.output_height);
        self.start_scope(
            "Xvfb",
            [
                "-displayfd",
                "1",
                "-screen",
                "0",
                &geometry,
                "-nolisten",
                "tcp",
                "-auth",
            ]
            .iter()
            .map(OsStr::new)
            .chain([authority.as_os_str()]),
        )?;
        let cookie =
            display::write_authority(&authority).map_err(|error| process_error("Xvfb", error))?;
        self.start_scope_process()?;

        let display = self.wait_for("Xvfb", |_, _| {
            Ok(fs::read_to_string(&display_file)
                .ok()
                .and_then(|ready| ready.strip_suffix('\n')?.parse::<u32>().ok()))
        })?;

        let config = self.directory.join("niri.kdl");
        fs::write(&config, NIRI_CONFIG).map_err(|error| process_error("niri", error))?;
        // Compare lock timestamps with a filesystem timestamp taken before
        // starting Niri. Filesystem clocks can have coarser precision.
        let started = fs::metadata(&config)
            .and_then(|info| info.modified())
            .map_err(|error| process_error("niri", error))?;
        let mut niri = self.scoped_command("niri");
        niri.arg("--config")
            .arg(config)
            .env("DISPLAY", format!(":{display}"))
            .env("XAUTHORITY", authority)
            .env("WINIT_UNIX_BACKEND", "x11")
            .env("WINIT_X11_SCALE_FACTOR", "1");
        self.compositor = Some(Compositor::new(
            self.spawn_scoped(niri, "niri", true)?,
            started,
        ));
        let (wayland, ipc) = self.wait_for("niri", |runtime, deadline| {
            let sockets = runtime
                .socket("wayland-", "")
                .zip(runtime.socket("niri.", ".sock"));
            let Some((wayland, ipc)) = sockets else {
                return Ok(None);
            };
            Ok(runtime
                .output_geometry(&ipc, deadline)?
                .map(|_| (wayland, ipc)))
        })?;
        display::resize_compositor_window(display, cookie, spec, Instant::now() + START_TIMEOUT)
            .map_err(|error| process_error("niri", error))?;
        self.wait_for("niri", |runtime, deadline| {
            Ok((runtime.output_geometry(&ipc, deadline)?
                == Some((spec.output_width, spec.output_height, 1.0)))
            .then_some(()))
        })?;

        let bus = self.start_session_bus(Some((&wayland, &ipc)), None)?;
        Ok(DesktopEndpoints::new(wayland, ipc, bus))
    }

    /// Starts the desktop's session bus and returns its address once the
    /// accessibility bus answers through it and accessibility is switched on
    /// there. `config` replaces the
    /// standard session configuration, for a check that needs a bus
    /// offering other services.
    fn start_session_bus(
        &mut self,
        display: Option<(&Path, &Path)>,
        config: Option<&Path>,
    ) -> Result<String, StartError> {
        // The bus and its activated services get only this desktop's
        // endpoints. The accessibility check has no display to give them.
        let address_file = self.directory.join("bus-address");
        let mut bus = self.scoped_command("dbus-daemon");
        match config {
            Some(config) => bus.arg("--config-file").arg(config),
            None => bus.arg("--session"),
        };
        bus.args(["--nofork", "--address=unix:runtime=yes", "--print-address"])
            // dbus-broker would delegate registry activation to the user's
            // systemd. Keep activation inside this desktop's scope.
            .env("ATSPI_DBUS_IMPLEMENTATION", "dbus-daemon")
            .stdout(
                File::create(&address_file).map_err(|error| process_error("dbus-daemon", error))?,
            );
        if let Some((wayland, ipc)) = display {
            bus.env("WAYLAND_DISPLAY", wayland).env("NIRI_SOCKET", ipc);
        }
        self.bus = Some(self.spawn_scoped(bus, "dbus-daemon", false)?);
        let bus = self.wait_for("dbus-daemon", |_, _| {
            Ok(fs::read_to_string(&address_file).ok().and_then(|address| {
                address
                    .strip_suffix('\n')
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned)
            }))
        })?;
        turn_accessibility_on(&bus).map_err(|error| process_error(ACCESSIBILITY_BUS, error))?;
        Ok(bus)
    }

    pub(super) fn is_running(&mut self) -> bool {
        self.compositor
            .as_ref()
            .is_none_or(|compositor| matches!(compositor.exit_status(), Ok(None)))
            && self
                .bus
                .as_mut()
                .is_none_or(|bus| matches!(bus.try_wait(), Ok(None)))
    }

    pub(super) fn directory(&self) -> &Path {
        &self.directory
    }

    pub(super) fn attach(&self, pid: u32) -> io::Result<()> {
        checked(
            self.manager_command("busctl")
                .args([
                    "--user",
                    "--timeout=5s",
                    "call",
                    "org.freedesktop.systemd1",
                    "/org/freedesktop/systemd1",
                    "org.freedesktop.systemd1.Manager",
                    "AttachProcessesToUnit",
                    "ssau",
                    &self.scope,
                    "",
                    "1",
                    &pid.to_string(),
                ])
                .output(),
        )
    }

    fn command(&self, program: &str) -> Command {
        let mut command = Command::new(program);
        for name in ["WAYLAND_DISPLAY", "NIRI_SOCKET", "DBUS_SESSION_BUS_ADDRESS"]
            .into_iter()
            .chain(FOREIGN_DESKTOP_VARIABLES.iter().copied())
            .chain(USER_DIRECTORY_OVERRIDES.iter().copied())
        {
            command.env_remove(name);
        }
        command
            .env("XDG_RUNTIME_DIR", &self.directory)
            .env("HOME", self.directory.join("home"))
            // Avoid the libdbus autolaunch fallback while the private bus
            // is still starting.
            .env("DBUS_SESSION_BUS_ADDRESS", "unix:runtime=yes");
        command
    }

    fn scoped_command(&self, program: &str) -> Command {
        let mut command = self.command("sh");
        // The child cannot exec and fork until systemd has placed it in
        // the scope. If attachment fails, EOF makes the child exit.
        command.args(["-c", "read -r ready && exec \"$@\"", "_", program]);
        command
    }

    /// Starts `command` in the desktop's scope. With `name_to_supervisor`,
    /// the supervisor is told its PID before it runs, so that a controller
    /// dying at any point after leaves the supervisor able to stop it.
    fn spawn_scoped(
        &mut self,
        mut command: Command,
        program: &'static str,
        name_to_supervisor: bool,
    ) -> Result<Child, StartError> {
        let mut child = command
            .stdin(Stdio::piped())
            .stderr(self.log_file(program)?)
            .spawn()
            .map_err(|error| process_error(program, error))?;
        let mut gate = child.stdin.take().expect("spawned with piped stdin");
        let pid = child.id();
        let started = if name_to_supervisor {
            self.tell_supervisor(&format!("{program} {pid}\n"))
        } else {
            Ok(())
        }
        .and_then(|()| {
            self.attach(pid)
                .and_then(|()| gate.write_all(b"start\n"))
                .map_err(|error| process_error(program, error))
        });
        if let Err(error) = started {
            drop(gate);
            let _ = child.wait();
            return Err(error);
        }
        Ok(child)
    }

    fn log_file(&self, program: &'static str) -> Result<File, StartError> {
        File::create(self.directory.join(format!("{program}.log")))
            .map_err(|error| process_error(program, error))
    }

    fn socket(&self, prefix: &str, suffix: &str) -> Option<PathBuf> {
        fs::read_dir(&self.directory)
            .ok()?
            .filter_map(Result::ok)
            .find(|entry| {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                name.starts_with(prefix)
                    && name.ends_with(suffix)
                    && entry.file_type().is_ok_and(|kind| kind.is_socket())
            })
            .map(|entry| entry.path())
    }

    fn wait_for<T>(
        &mut self,
        program: &'static str,
        mut probe: impl FnMut(&Self, Instant) -> Result<Option<T>, StartError>,
    ) -> Result<T, StartError> {
        let deadline = Instant::now() + START_TIMEOUT;
        loop {
            if let Some((supervisor, _)) = &mut self.supervisor
                && let Some(status) = supervisor
                    .try_wait()
                    .map_err(|error| process_error(program, error))?
            {
                return Err(process_error(
                    program,
                    format!("desktop supervisor exited with {status}"),
                ));
            }
            if let Some(compositor) = &self.compositor
                && let Some(status) = compositor
                    .exit_status()
                    .map_err(|error| process_error("niri", error))?
            {
                return Err(process_error("niri", status));
            }
            if let Some(bus) = &mut self.bus
                && let Some(status) = bus
                    .try_wait()
                    .map_err(|error| process_error("dbus-daemon", error))?
            {
                return Err(process_error(
                    "dbus-daemon",
                    format!("process exited with {status}"),
                ));
            }
            if let Some(value) = probe(self, deadline)? {
                return Ok(value);
            }
            if self.directory.join("scope-exit").exists() {
                let log = fs::read_to_string(self.directory.join("scope.log")).unwrap_or_default();
                return Err(process_error(
                    program,
                    format!("the scope's first process exited: {}", log.trim()),
                ));
            }
            if Instant::now() >= deadline {
                return Err(self.readiness_timeout(program));
            }
            thread::sleep(
                deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(25)),
            );
        }
    }

    fn output_geometry(
        &self,
        ipc: &Path,
        deadline: Instant,
    ) -> Result<Option<(u32, u32, f64)>, StartError> {
        let probe_deadline = deadline.min(Instant::now() + Duration::from_millis(250));
        match read_output_geometry(ipc, probe_deadline) {
            Err(InspectionError::NiriIo(error))
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound
                        | io::ErrorKind::ConnectionRefused
                        | io::ErrorKind::TimedOut
                ) =>
            {
                Ok(None)
            }
            result => result.map_err(|error| self.readiness_error("niri", &error.to_string())),
        }
    }

    fn readiness_timeout(&self, program: &'static str) -> StartError {
        self.readiness_error(program, "timed out waiting for readiness")
    }

    fn readiness_error(&self, program: &'static str, reason: &str) -> StartError {
        let name = if program == "Xvfb" {
            "scope.log".into()
        } else {
            format!("{program}.log")
        };
        let log = fs::read_to_string(self.directory.join(name)).unwrap_or_default();
        let detail = if log.trim().is_empty() {
            reason.to_owned()
        } else {
            format!("{reason}: {}", log.trim())
        };
        process_error(program, detail)
    }

    pub(super) fn end(mut self) -> Ending {
        self.close()
    }

    fn close(&mut self) -> Ending {
        self.close_with_timeout(SUPERVISOR_STOP_TIMEOUT)
    }

    fn close_with_timeout(&mut self, timeout: Duration) -> Ending {
        let Some((mut supervisor, keep_open)) = self.supervisor.take() else {
            return Ending::default();
        };
        if let Some(compositor) = &self.compositor {
            compositor.request_stop();
        }
        drop(keep_open);
        let stopped = wait_for_exit(&mut supervisor, Instant::now() + timeout);
        let mut ending = Ending {
            supervisor: match &stopped {
                Ok(status) if status.success() => None,
                Ok(status) => Some(format!(
                    "the private desktop's supervisor exited with {status}"
                )),
                Err(error) => Some(format!(
                    "could not wait for the private desktop's supervisor: {error}"
                )),
            },
            unended: None,
        };
        let scope_stopped = if ending.supervisor.is_none() {
            true
        } else {
            if stopped.is_err() {
                let _ = supervisor.kill();
                let _ = wait_for_exit(&mut supervisor, Instant::now() + Duration::from_secs(1));
            }
            match self.stop_abandoned_scope() {
                Ok(()) => true,
                Err(error) => {
                    ending.leave(format!("could not stop {}: {error}", self.scope));
                    false
                }
            }
        };
        if let Some(mut compositor) = self.compositor.take()
            && let Err(error) = compositor.finish(scope_stopped)
        {
            ending.leave(format!(
                "could not finish the private desktop's compositor: {error}"
            ));
        }
        if let Some(mut bus) = self.bus.take() {
            if let Err(error) = bus.kill()
                && error.kind() != io::ErrorKind::InvalidInput
            {
                ending.leave(format!("could not end the private session bus: {error}"));
            }
            if let Err(error) = wait_for_exit(&mut bus, Instant::now() + Duration::from_secs(1)) {
                ending.leave(format!("could not reap the private session bus: {error}"));
            }
        }
        if let Err(error) = remove_runtime_directory(&self.directory) {
            ending.leave(format!("could not remove the runtime directory: {error}"));
        }
        ending
    }

    fn stop_abandoned_scope(&self) -> io::Result<()> {
        if let Some(group) = &self.scope_group
            && kill_scope(group, Instant::now() + Duration::from_secs(1)).is_ok()
        {
            return Ok(());
        }
        let output = self
            .manager_command("timeout")
            .args([
                "--kill-after=1s",
                "7s",
                "systemctl",
                "--user",
                "stop",
                &self.scope,
            ])
            .output()?;
        if output.status.code() == Some(5) {
            return Ok(());
        }
        checked(Ok(output))
    }
}

fn kill_scope(group: &Path, deadline: Instant) -> io::Result<()> {
    // The user manager delegates this scope to the same user. The kernel
    // can end its whole subtree even when the user manager has stalled.
    match fs::OpenOptions::new()
        .write(true)
        .open(group.join("cgroup.kill"))
    {
        Ok(mut file) => file.write_all(b"1")?,
        Err(error) if error.kind() == io::ErrorKind::NotFound && !group.exists() => return Ok(()),
        Err(error) => return Err(error),
    }
    loop {
        match fs::read_to_string(group.join("cgroup.events")) {
            Ok(events) if events.lines().any(|line| line == "populated 0") => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
            Ok(_) => {}
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the desktop scope is still populated",
            ));
        }
        thread::sleep(remaining.min(Duration::from_millis(10)));
    }
}

/// What ending a runtime found: a supervisor that did not end cleanly, and
/// apart from that, what could not be ended or removed and so stays behind.
#[derive(Debug, Default)]
pub(super) struct Ending {
    supervisor: Option<String>,
    unended: Option<String>,
}

impl Ending {
    fn leave(&mut self, detail: String) {
        self.unended = Some(match self.unended.take() {
            Some(earlier) => format!("{earlier}; {detail}"),
            None => detail,
        });
    }

    /// Whether a process, the scope or the runtime directory outlived the
    /// end. A supervisor that failed behind a desktop that was then ended
    /// in full leaves nothing.
    pub(super) fn left_behind(&self) -> bool {
        self.unended.is_some()
    }

    /// Everything that went wrong where something outlived the end, or
    /// `None` when nothing did.
    pub(super) fn cleanup_limitation(&self) -> Option<String> {
        self.left_behind().then(|| self.problems()).flatten()
    }

    /// Everything that went wrong, or `None` when the runtime ended cleanly.
    pub(super) fn problems(&self) -> Option<String> {
        match (&self.supervisor, &self.unended) {
            (None, None) => None,
            (Some(only), None) | (None, Some(only)) => Some(only.clone()),
            (Some(supervisor), Some(unended)) => Some(format!("{supervisor}; {unended}")),
        }
    }
}

fn wait_for_exit(child: &mut Child, deadline: Instant) -> io::Result<ExitStatus> {
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "process did not exit before the deadline",
            ));
        }
        thread::sleep(remaining.min(Duration::from_millis(10)));
    }
}

fn remove_runtime_directory(directory: &Path) -> io::Result<()> {
    match fs::remove_dir_all(directory) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn spawn_ready_supervisor(
    command: &mut Command,
    directory: &Path,
    timeout: Duration,
) -> Result<(Child, ChildStdin), StartError> {
    // Own the directory before starting the supervisor. It takes over
    // cleanup at readiness, and may be killed before it can clean up itself.
    fs::DirBuilder::new()
        .mode(0o700)
        .create(directory)
        .map_err(|error| process_error("runtime directory", error))?;
    let deadline = Instant::now() + timeout;
    let mut child = match command.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn() {
        Ok(child) => child,
        Err(error) => return Err(supervisor_start_error(directory, error)),
    };
    let keep_open = child.stdin.take().expect("spawned with piped stdin");
    let mut stdout = child.stdout.take().expect("spawned with piped stdout");
    if let Err(error) = read_supervisor_ready(&mut stdout, deadline) {
        // EOF lets a supervisor that reached its handshake remove the
        // directory. A systemd-run still waiting on the manager has no reader.
        drop(keep_open);
        if wait_for_exit(&mut child, Instant::now() + Duration::from_millis(250)).is_err() {
            let _ = child.kill();
            let _ = child.wait();
        }
        return Err(supervisor_start_error(directory, error));
    }
    Ok((child, keep_open))
}

fn supervisor_start_error(directory: &Path, error: io::Error) -> StartError {
    match remove_runtime_directory(directory) {
        Ok(()) => process_error("desktop supervisor", error),
        Err(cleanup) => process_error(
            "desktop supervisor",
            format!("{error}. Could not remove the runtime directory: {cleanup}"),
        ),
    }
}

fn read_supervisor_ready(stdout: &mut ChildStdout, deadline: Instant) -> io::Result<()> {
    let mut message = [0; b"ready\n".len()];
    let mut unread = message.as_mut_slice();
    while !unread.is_empty() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "timed out waiting for readiness",
            ));
        }
        let mut descriptors = [PollFd::new(stdout.as_fd(), PollFlags::POLLIN)];
        let timeout = remaining.as_millis().clamp(1, u128::from(u16::MAX)) as u16;
        match poll(&mut descriptors, timeout) {
            Ok(0) | Err(Errno::EINTR) => continue,
            Ok(_) => {}
            Err(error) => return Err(error.into()),
        }
        match stdout.read(unread) {
            Ok(0) => break,
            Ok(count) => unread = &mut unread[count..],
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    if &message != b"ready\n" {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid desktop supervisor readiness reply",
        ));
    }
    Ok(())
}

impl Drop for Runtime {
    fn drop(&mut self) {
        if let Some(error) = self.close().problems() {
            eprintln!("Waldo private desktop cleanup: {error}");
        }
    }
}

fn runtime_identifier() -> String {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!(
        "{}-{nonce:x}-{}",
        std::process::id(),
        NEXT_SCOPE.fetch_add(1, Ordering::Relaxed)
    )
}

/// What checking the accessibility service found.
#[derive(Debug, Default)]
pub(super) struct AccessibilityCheck {
    /// Why a private desktop could not use the service, or `None` when it
    /// answered.
    pub(super) limitation: Option<String>,
    /// The check could not end what it started, which stays behind.
    pub(super) left_behind: bool,
}

/// Checks the accessibility service as a private desktop would reach it: a
/// scope of its own holding a session bus, asked for the AT-SPI bus, which
/// must then answer. Everything the check started is ended before it
/// returns.
pub(super) fn check_accessibility_service(bus_config: Option<&Path>) -> AccessibilityCheck {
    let directory = std::env::var_os("XDG_RUNTIME_DIR")
        .map_or_else(std::env::temp_dir, PathBuf::from)
        .join(format!("waldo-a11y-{}", runtime_identifier()));
    check_in_runtime(Runtime::new(directory), |runtime| {
        runtime
            .start_scope("sleep", ["infinity"])
            .and_then(|()| runtime.start_scope_process())
            .and_then(|()| runtime.start_session_bus(None, bus_config))
            .map(drop)
    })
}

/// Asks the service through `ask` in `runtime`, then ends the runtime and
/// judges both.
fn check_in_runtime(
    mut runtime: Runtime,
    ask: impl FnOnce(&mut Runtime) -> Result<(), StartError>,
) -> AccessibilityCheck {
    let answered = ask(&mut runtime);
    accessibility_check(answered, &runtime.end())
}

/// What a check found, from whether the accessibility service answered and
/// what ending the check's runtime found. A check that ended in full is
/// worth asking again even where its supervisor failed.
fn accessibility_check<T>(answered: Result<T, StartError>, ending: &Ending) -> AccessibilityCheck {
    let left_behind = ending.left_behind();
    let limitation = match (answered, ending.problems()) {
        (Err(error), _) => Some(error.to_string()),
        (Ok(_), Some(problems)) if left_behind => Some(format!(
            "the accessibility check could not end what it started: {problems}"
        )),
        (Ok(_), Some(problems)) => Some(format!(
            "the accessibility check answered but ended badly: {problems}"
        )),
        (Ok(_), None) => None,
    };
    AccessibilityCheck {
        limitation: limitation
            .map(|reason| format!("a private desktop needs a working AT-SPI service: {reason}")),
        left_behind,
    }
}

pub(super) fn manager_limitation() -> Option<String> {
    checked(
        manager_command("busctl")
            .args([
                "--user",
                "--timeout=2s",
                "status",
                "org.freedesktop.systemd1",
            ])
            .output(),
    )
    .err()
    .map(|error| format!("a private desktop needs a running systemd user manager: {error}"))
}

fn manager_command(program: &str) -> Command {
    let mut command = Command::new(program);
    command.env_remove("DBUS_SESSION_BUS_ADDRESS");
    command
}

fn checked(output: io::Result<Output>) -> io::Result<()> {
    let output = output?;
    if output.status.success() {
        Ok(())
    } else {
        let detail = String::from_utf8_lossy(&output.stderr);
        Err(io::Error::other(format!(
            "{}: {}",
            output.status,
            detail.trim()
        )))
    }
}

fn process_error(program: &'static str, error: impl std::fmt::Display) -> StartError {
    StartError::Process {
        program,
        detail: error.to_string(),
    }
}

/// Checks that the accessibility bus answers through the session bus at
/// `session_address`, and turns on that session's accessibility switch.
///
/// Browsers, Qt and Electron list their elements only in a session whose
/// switch is on, and Chromium looks at it only as it starts, so it is on
/// before anything is launched. The launcher keeps the switch in the
/// session's settings, which on a private desktop lie in the desktop's own
/// home directory.
fn turn_accessibility_on(session_address: &str) -> zbus::Result<()> {
    let timeout = Duration::from_secs(5);
    let session = BusBuilder::address(session_address)?
        .method_timeout(timeout)
        .build()?;
    let launcher = Proxy::new(&session, "org.a11y.Bus", "/org/a11y/bus", "org.a11y.Bus")?;
    let address: String = launcher.call("GetAddress", &())?;
    let accessibility = BusBuilder::address(address.as_str())?
        .method_timeout(timeout)
        .build()?;
    let registry = Proxy::new(
        &accessibility,
        "org.a11y.atspi.Registry",
        "/org/a11y/atspi/accessible/root",
        "org.freedesktop.DBus.Peer",
    )?;
    registry.call::<_, _, ()>("Ping", &())?;
    Proxy::new(&session, "org.a11y.Bus", "/org/a11y/bus", "org.a11y.Status")?
        .set_property("IsEnabled", true)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        io::{BufRead, BufReader, Write},
        os::unix::net::UnixListener,
        path::{Path, PathBuf},
        process::{Command, Stdio},
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        thread,
        time::{Duration, Instant},
    };

    use super::{
        AccessibilityCheck, Ending, NIRI_CONFIG, Runtime, accessibility_check,
        check_accessibility_service, check_in_runtime, spawn_ready_supervisor,
    };
    use crate::StartError;

    /// The scopes and runtime directories of accessibility checks this
    /// process ran that are still present.
    fn checks_left() -> Vec<String> {
        let prefix = format!("waldo-a11y-{}-", std::process::id());
        let runtime = std::env::var_os("XDG_RUNTIME_DIR")
            .map_or_else(std::env::temp_dir, std::path::PathBuf::from);
        let mut left: Vec<String> = fs::read_dir(runtime)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(&prefix))
            .collect();
        let units = Command::new("systemctl")
            .args(["--user", "list-units", "--all", "--plain", "--no-legend"])
            .arg(format!("waldo-desktop-{}-*", std::process::id()))
            .output()
            .unwrap();
        left.extend(
            String::from_utf8_lossy(&units.stdout)
                .lines()
                .map(str::to_owned),
        );
        left
    }

    // Both checks name their scopes after this process, so they run in
    // one test to see each leave nothing of its own behind.
    #[test]
    #[ignore = "requires dbus-daemon, AT-SPI and a systemd user manager"]
    fn the_accessibility_check_answers_either_way_and_leaves_nothing_behind() {
        // AT-SPI is a documented prerequisite of private desktops: a machine
        // that has their programs but not the service fails here, naming it.
        let AccessibilityCheck {
            limitation,
            left_behind,
        } = check_accessibility_service(None);
        assert_eq!(limitation, None);
        assert!(!left_behind);
        assert_eq!(checks_left(), Vec::<String>::new());

        // A session bus offering no services has no AT-SPI bus to give.
        let directory =
            std::env::temp_dir().join(format!("waldo-a11y-test-{}", std::process::id()));
        fs::create_dir_all(&directory).unwrap();
        let config = directory.join("session.conf");
        fs::write(
            &config,
            r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>unix:runtime=yes</listen>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>
"#,
        )
        .unwrap();
        let unanswered = check_accessibility_service(Some(&config));
        fs::remove_dir_all(&directory).unwrap();
        let limitation = unanswered.limitation.unwrap();
        assert!(limitation.contains("AT-SPI"), "{limitation}");
        assert!(limitation.contains("org.a11y.Bus"), "{limitation}");
        assert!(!unanswered.left_behind);
        assert_eq!(checks_left(), Vec::<String>::new());
    }

    #[test]
    fn ending_a_desktop_reports_a_limitation_when_something_is_left_behind() {
        let root = nix::unistd::mkdtemp(&std::env::temp_dir().join("waldo-end-XXXXXX")).unwrap();
        let clean = root.join("desktop");
        fs::create_dir(&clean).unwrap();
        let blocked = root.join("unexpected-file");
        fs::write(&blocked, b"blocks directory removal").unwrap();

        let end = |path| {
            crate::PrivateDesktop {
                runtime: failing_supervisor_runtime(&root, path),
                endpoints: waldo_endpoints::DesktopEndpoints::new(
                    root.join("wayland"),
                    root.join("niri"),
                    String::new(),
                ),
                x11_display: Err("unused in this test".into()),
            }
            .end()
        };
        let clean_result = end(clean.clone());
        let blocked_result = end(blocked.clone());
        let (directory_removed, file_remains) = (!clean.exists(), blocked.is_file());
        fs::remove_dir_all(root).unwrap();

        assert!(directory_removed);
        assert_eq!(clean_result, None);
        assert!(file_remains);
        let limitation = blocked_result.expect("the desktop left a file behind");
        assert!(
            limitation.contains("could not remove the runtime directory"),
            "{limitation}"
        );
        assert!(
            limitation.contains("exited with exit status: 3"),
            "{limitation}"
        );
    }

    /// A runtime in `directory` whose supervisor fails as it is told to
    /// stop, over a scope the kernel has already emptied and removed.
    fn failing_supervisor_runtime(root: &Path, directory: PathBuf) -> Runtime {
        let mut runtime = Runtime::new(directory);
        runtime.scope_group = Some(root.join("removed-group"));
        let mut supervisor = Command::new("sh")
            .args(["-c", "read -r _; exit 3"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let keep_open = supervisor.stdin.take().unwrap();
        runtime.supervisor = Some((supervisor, keep_open));
        runtime
    }

    #[test]
    fn a_check_whose_supervisor_alone_failed_is_asked_again() {
        let root =
            nix::unistd::mkdtemp(&std::env::temp_dir().join("waldo-recheck-XXXXXX")).unwrap();
        let checks = Arc::new(AtomicUsize::new(0));
        let readiness = crate::Readiness::with_check(Duration::ZERO, {
            let root = root.clone();
            let checks = Arc::clone(&checks);
            move || {
                let check = checks.fetch_add(1, Ordering::SeqCst);
                let directory = root.join(format!("check-{check}"));
                fs::create_dir(&directory).unwrap();
                check_in_runtime(failing_supervisor_runtime(&root, directory), |_| Ok(()))
            }
        });

        let limitation = readiness.accessibility_limitation().unwrap();
        assert!(limitation.contains("ended badly"), "{limitation}");
        assert!(limitation.contains("exit status: 3"), "{limitation}");
        // The old answer comes back at once and a second check begins
        // behind it, since the first left nothing behind.
        assert!(readiness.accessibility_limitation().is_some());
        let deadline = Instant::now() + Duration::from_secs(30);
        while checks.load(Ordering::SeqCst) < 2 || readiness.kept().checking {
            assert!(Instant::now() < deadline, "no second check began");
            thread::sleep(Duration::from_millis(5));
        }
        let leftovers = fs::read_dir(&root).unwrap().count();
        fs::remove_dir_all(root).unwrap();
        assert_eq!(leftovers, 0, "a check left its runtime directory");
    }

    #[test]
    fn an_accessibility_check_counts_only_what_its_end_could_not_remove_as_left_behind() {
        let failed_supervisor = Ending {
            supervisor: Some("the private desktop's supervisor exited with 1".to_owned()),
            unended: None,
        };
        let check = accessibility_check(Ok(()), &failed_supervisor);
        assert!(!check.left_behind);
        let limitation = check.limitation.unwrap();
        assert!(limitation.contains("ended badly"), "{limitation}");
        assert!(limitation.contains("exited with 1"), "{limitation}");

        let mut unended = Ending::default();
        unended.leave("could not remove the runtime directory: busy".to_owned());
        let check = accessibility_check(Ok(()), &unended);
        assert!(check.left_behind);
        let limitation = check.limitation.unwrap();
        assert!(
            limitation.contains("could not end what it started"),
            "{limitation}"
        );

        let refused: Result<(), _> = Err(StartError::Process {
            program: super::ACCESSIBILITY_BUS,
            detail: "org.a11y.Bus was not provided".to_owned(),
        });
        let check = accessibility_check(refused, &failed_supervisor);
        assert!(!check.left_behind);
        assert!(check.limitation.unwrap().contains("org.a11y.Bus"));

        let check = accessibility_check(Ok(()), &Ending::default());
        assert_eq!(check.limitation, None);
        assert!(!check.left_behind);
    }

    #[test]
    fn supervisor_that_stalls_after_partial_readiness_is_stopped() {
        let root =
            nix::unistd::mkdtemp(&std::env::temp_dir().join("waldo-supervisor-XXXXXX")).unwrap();
        let directory = root.join("desktop");
        let pid_file = root.join("pid");
        // A shell stopped before it has run says nothing, so it is given
        // longer where the machine was too busy to run it in time.
        let stall = |command: &mut Command, ran: &Path| {
            for milliseconds in [250, 2_000, 8_000, 30_000] {
                let timeout = Duration::from_millis(milliseconds);
                let error = spawn_ready_supervisor(command, &directory, timeout).unwrap_err();
                if fs::metadata(ran).is_ok_and(|file| file.len() > 0) {
                    return error.to_string();
                }
            }
            panic!("the stalled supervisor never ran");
        };
        let mut command = Command::new("sh");
        command
            .args([
                "-c",
                r#"printf '%s' "$$" > "$1"; printf rea; exec sleep 600"#,
                "_",
            ])
            .arg(&pid_file);
        let error = stall(&mut command, &pid_file);

        assert!(error.contains("timed out waiting for readiness"), "{error}");
        let pid = fs::read_to_string(pid_file)
            .unwrap()
            .parse::<i32>()
            .unwrap();
        assert_eq!(
            nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None),
            Err(nix::errno::Errno::ESRCH),
        );
        assert!(!directory.exists());

        // On a retry the real supervisor can take the same directory and
        // clean it up on EOF during its readiness handshake.
        let mut retry = Command::new("sh");
        let script = format!(
            r#"proof=$3
printf() {{ command printf rea; }}
rm() {{
    command rm "$@" || return
    [ ! -e "$directory" ] && echo cleaned > "$proof"
}}
{}"#,
            include_str!("supervise.sh")
        );
        retry
            .args(["-c", &script, "_"])
            .arg(&directory)
            .arg("unused.scope")
            .arg(root.join("cleaned-on-eof"));
        stall(&mut retry, &root.join("cleaned-on-eof"));
        assert!(!directory.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn supervisor_spawn_failure_removes_the_runtime_directory() {
        let root = nix::unistd::mkdtemp(&std::env::temp_dir().join("waldo-spawn-XXXXXX")).unwrap();
        let directory = root.join("desktop");
        let error = spawn_ready_supervisor(
            &mut Command::new(root.join("missing-supervisor")),
            &directory,
            Duration::from_secs(1),
        )
        .unwrap_err();
        let removed = !directory.exists();
        fs::remove_dir_all(root).unwrap();
        assert!(removed, "startup left its runtime directory");
        assert!(error.to_string().contains("No such file"), "{error}");
    }

    #[test]
    fn a_rejected_niri_readiness_probe_reports_the_ipc_error_and_log() {
        let directory =
            nix::unistd::mkdtemp(&std::env::temp_dir().join("waldo-probe-XXXXXX")).unwrap();
        let path = directory.join("niri.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let peer = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(30)))
                .unwrap();
            let mut request = String::new();
            BufReader::new(&stream).read_line(&mut request).unwrap();
            assert_eq!(request.trim(), r#""Outputs""#);
            stream
                .write_all(b"{\"Err\":\"output probe refused\"}\n")
                .unwrap();
        });
        fs::write(directory.join("niri.log"), "compositor fixture diagnostic").unwrap();
        let mut runtime = Runtime::new(directory.clone());
        let error = runtime
            .wait_for("niri", |runtime, deadline| {
                runtime.output_geometry(&path, deadline)
            })
            .unwrap_err();
        peer.join().unwrap();
        fs::remove_dir_all(directory).unwrap();
        let detail = error.to_string();
        assert!(detail.contains("output probe refused"), "{detail}");
        assert!(detail.contains("compositor fixture diagnostic"), "{detail}");
    }

    /// A `PATH` on which `systemctl` answers nothing, as from a user
    /// manager that has stalled, while the rest of the manager's tools are
    /// the real ones.
    fn stalled_manager_path() -> std::ffi::OsString {
        let mut path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/stalled-manager")
            .into_os_string();
        path.push(":");
        path.push(std::env::var_os("PATH").unwrap_or_default());
        path
    }

    /// Starts a scope holding one sleeping process and returns its
    /// `cgroup.events`, which it checks is populated.
    fn start_sleeping_scope(runtime: &mut Runtime) -> std::path::PathBuf {
        runtime.start_scope("sleep", ["60"]).unwrap();
        runtime.start_scope_process().unwrap();
        let group = fs::read_to_string(runtime.directory.join("scope-group")).unwrap();
        let events = Path::new("/sys/fs/cgroup")
            .join(group.trim().strip_prefix('/').unwrap())
            .join("cgroup.events");
        assert!(
            fs::read_to_string(&events)
                .unwrap()
                .lines()
                .any(|line| line == "populated 1")
        );
        events
    }

    fn assert_emptied(events: &Path) {
        match fs::read_to_string(events) {
            Ok(contents) => assert!(
                contents.lines().any(|line| line == "populated 0"),
                "{contents}"
            ),
            Err(error) => assert_eq!(error.kind(), std::io::ErrorKind::NotFound),
        }
    }

    #[test]
    #[ignore = "requires a systemd user manager with cgroup v2"]
    fn a_dead_or_stalled_supervisor_leaves_no_scope_or_runtime_directory() {
        use nix::{
            errno::Errno,
            sys::signal::{Signal, kill},
            unistd::Pid,
        };

        let root =
            nix::unistd::mkdtemp(&std::env::temp_dir().join("waldo-recover-XXXXXX")).unwrap();
        let stalled = stalled_manager_path();
        // With the scope's group known, the kernel empties it while the
        // user manager answers nothing. Without it, the manager is asked.
        for (signal, group_kept) in [
            (Signal::SIGKILL, true),
            (Signal::SIGSTOP, true),
            (Signal::SIGKILL, false),
            (Signal::SIGSTOP, false),
        ] {
            let directory = root.join(format!("desktop-{signal}-{group_kept}"));
            let mut runtime = Runtime::new(directory.clone());
            if group_kept {
                runtime.manager_path = Some(stalled.clone());
            }
            let events = start_sleeping_scope(&mut runtime);
            if !group_kept {
                // Forgotten, the group leaves only the user manager to
                // stop the scope.
                fs::remove_file(directory.join("scope-group")).unwrap();
                runtime.scope_group = None;
            }

            let (supervisor, _) = runtime.supervisor.as_ref().unwrap();
            let supervisor = Pid::from_raw(supervisor.id().try_into().unwrap());
            kill(supervisor, signal).unwrap();
            let started = Instant::now();
            let ending = runtime.close_with_timeout(Duration::from_millis(200));
            let case = format!("{signal} with the group kept: {group_kept}");
            assert!(
                started.elapsed() < super::SUPERVISOR_STOP_TIMEOUT,
                "{case}: took {:?}",
                started.elapsed()
            );
            let problems = ending.problems().unwrap();
            assert!(problems.contains("supervisor"), "{case}: {problems}");
            assert!(!ending.left_behind(), "{case}: {problems}");
            assert_eq!(ending.cleanup_limitation(), None, "{case}");
            assert_eq!(kill(supervisor, None), Err(Errno::ESRCH), "{case}");
            assert!(!directory.exists(), "{case}");
            assert_emptied(&events);
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[ignore = "requires a systemd user manager with cgroup v2"]
    fn the_supervisor_empties_its_scope_when_the_user_manager_stalls() {
        let root =
            nix::unistd::mkdtemp(&std::env::temp_dir().join("waldo-stalled-XXXXXX")).unwrap();
        let directory = root.join("desktop");
        let mut runtime = Runtime::new(directory.clone());
        runtime.manager_path = Some(stalled_manager_path());
        let events = start_sleeping_scope(&mut runtime);

        // The supervisor's own stop outlasts its bound on the manager and
        // falls back to the kernel, inside the controller's wait for it.
        let started = Instant::now();
        let ending = runtime.close();
        assert_eq!(ending.problems(), None);
        assert!(started.elapsed() < super::SUPERVISOR_STOP_TIMEOUT);
        assert!(!directory.exists());
        assert_emptied(&events);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_supervisor_script_survives_systemd_run_substitution() {
        // systemd-run replaces each braced variable in its arguments, an
        // unknown one with nothing, before the shell sees the script.
        assert!(!include_str!("supervise.sh").contains("${"));
    }

    #[test]
    fn xvfb_timeout_reports_the_scope_process_log() {
        let directory = nix::unistd::mkdtemp(&std::env::temp_dir().join("wxf-XXXXXX")).unwrap();
        let runtime = Runtime::new(directory.clone());
        fs::write(
            directory.join("scope.log"),
            "fixture Xvfb could not initialise\n",
        )
        .unwrap();
        let message = runtime.readiness_timeout("Xvfb").to_string();
        fs::remove_dir_all(directory).unwrap();
        assert_eq!(
            message,
            "the private desktop's Xvfb did not start: timed out waiting for readiness: fixture Xvfb could not initialise"
        );
    }

    #[test]
    #[ignore = "requires the Niri binary"]
    fn the_nested_compositor_accepts_its_configuration() {
        let directory =
            std::env::temp_dir().join(format!("waldo-niri-config-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let config = directory.join("niri.kdl");
        std::fs::write(&config, NIRI_CONFIG).unwrap();
        let validated = Command::new("niri")
            .arg("validate")
            .arg("--config")
            .arg(&config)
            .output();
        std::fs::remove_dir_all(&directory).unwrap();
        // Niri falls back to its defaults when its configuration does not
        // parse, so a broken configuration shows only as gaps and
        // half-width windows.
        let validated = validated.expect("run niri validate");
        assert!(
            validated.status.success(),
            "niri rejected the nested desktop's configuration: {}",
            String::from_utf8_lossy(&validated.stderr)
        );
    }
}
