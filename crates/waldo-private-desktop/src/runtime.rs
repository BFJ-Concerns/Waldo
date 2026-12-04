use std::{
    ffi::OsStr,
    fs::{self, File},
    io::{self, Read, Write},
    os::fd::AsFd,
    os::unix::fs::{DirBuilderExt, FileTypeExt},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Output, Stdio},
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
use waldo_niri::read_output_geometry;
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
/// The process a start names when the private session bus gave no
/// answering accessibility bus.
pub(super) const ACCESSIBILITY_BUS: &str = "accessibility bus";
static NEXT_SCOPE: AtomicU64 = AtomicU64::new(1);

#[derive(Debug)]
pub(super) struct Runtime {
    directory: PathBuf,
    scope: String,
    compositor: Option<Compositor>,
    bus: Option<Child>,
    supervisor: Option<(Child, ChildStdin)>,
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
            compositor: None,
            bus: None,
            supervisor: None,
        }
    }

    fn start_scope(
        &mut self,
        program: &str,
        arguments: impl IntoIterator<Item = impl AsRef<OsStr>>,
    ) -> Result<(), StartError> {
        let mut supervisor = manager_command("systemd-run");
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
        self.wait_for("desktop supervisor", |runtime, _| {
            runtime.directory.join("scope-ready").exists().then_some(())
        })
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
            fs::read_to_string(&display_file)
                .ok()?
                .strip_suffix('\n')?
                .parse::<u32>()
                .ok()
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
            let wayland = runtime.socket("wayland-", "")?;
            let ipc = runtime.socket("niri.", ".sock")?;
            output_geometry(&ipc, deadline).map(|_| (wayland, ipc))
        })?;
        display::resize_compositor_window(display, cookie, spec, Instant::now() + START_TIMEOUT)
            .map_err(|error| process_error("niri", error))?;
        self.wait_for("niri", |_, deadline| {
            (output_geometry(&ipc, deadline)? == (spec.output_width, spec.output_height, 1.0))
                .then_some(())
        })?;

        let bus = self.start_session_bus(Some((&wayland, &ipc)), None)?;
        Ok(DesktopEndpoints::new(wayland, ipc, bus))
    }

    /// Starts the desktop's session bus and returns its address once the
    /// accessibility bus answers through it. `config` replaces the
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
            let address = fs::read_to_string(&address_file).ok()?;
            address
                .strip_suffix('\n')
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        })?;
        check_accessibility(&bus).map_err(|error| process_error(ACCESSIBILITY_BUS, error))?;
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
            manager_command("busctl")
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
        mut probe: impl FnMut(&Self, Instant) -> Option<T>,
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
            if let Some(value) = probe(self, deadline) {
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

    fn readiness_timeout(&self, program: &'static str) -> StartError {
        let name = if program == "Xvfb" {
            "scope.log".into()
        } else {
            format!("{program}.log")
        };
        let log = fs::read_to_string(self.directory.join(name)).unwrap_or_default();
        let detail = if log.trim().is_empty() {
            "timed out waiting for readiness".to_owned()
        } else {
            format!("timed out waiting for readiness: {}", log.trim())
        };
        process_error(program, detail)
    }

    pub(super) fn end(mut self) -> Option<String> {
        self.close()
    }

    fn close(&mut self) -> Option<String> {
        let (mut supervisor, keep_open) = self.supervisor.take()?;
        if let Some(compositor) = &self.compositor {
            compositor.request_stop();
        }
        drop(keep_open);
        let stopped = supervisor.wait();
        let mut limitation = match stopped {
            Ok(status) if status.success() => None,
            Ok(status) => Some(format!(
                "the private desktop's supervisor exited with {status}"
            )),
            Err(error) => Some(format!(
                "could not wait for the private desktop's supervisor: {error}"
            )),
        };
        if let Some(mut compositor) = self.compositor.take()
            && let Err(error) = compositor.finish(limitation.is_none())
        {
            let detail = format!("could not finish the private desktop's compositor: {error}");
            limitation = Some(match limitation {
                Some(earlier) => format!("{earlier}; {detail}"),
                None => detail,
            });
        }
        if let Some(mut bus) = self.bus.take() {
            if limitation.is_some() {
                let _ = bus.kill();
            }
            let _ = bus.wait();
        }
        limitation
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
        let grace = Instant::now() + Duration::from_millis(250);
        loop {
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if Instant::now() < grace => thread::sleep(Duration::from_millis(10)),
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
            }
        }
        return Err(supervisor_start_error(directory, error));
    }
    Ok((child, keep_open))
}

fn supervisor_start_error(directory: &Path, error: io::Error) -> StartError {
    match fs::remove_dir_all(directory) {
        Ok(()) => process_error("desktop supervisor", error),
        Err(cleanup) if cleanup.kind() == io::ErrorKind::NotFound => {
            process_error("desktop supervisor", error)
        }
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
        if let Some(error) = self.close() {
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
    let mut runtime = Runtime::new(directory);
    let answered = runtime
        .start_scope("sleep", ["infinity"])
        .and_then(|()| runtime.start_scope_process())
        .and_then(|()| runtime.start_session_bus(None, bus_config));
    let unended = runtime.end();
    let limitation = match (answered, &unended) {
        (Err(error), _) => Some(error.to_string()),
        (Ok(_), Some(unended)) => Some(format!(
            "the accessibility check could not end what it started: {unended}"
        )),
        (Ok(_), None) => None,
    };
    AccessibilityCheck {
        limitation: limitation
            .map(|reason| format!("a private desktop needs a working AT-SPI service: {reason}")),
        left_behind: unended.is_some(),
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

fn output_geometry(ipc: &Path, deadline: Instant) -> Option<(u32, u32, f64)> {
    let probe_deadline = deadline.min(Instant::now() + Duration::from_millis(250));
    read_output_geometry(ipc, probe_deadline).ok().flatten()
}

fn check_accessibility(session_address: &str) -> zbus::Result<()> {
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
    registry.call("Ping", &())
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        process::Command,
        time::{Duration, Instant},
    };

    use super::{
        AccessibilityCheck, NIRI_CONFIG, Runtime, check_accessibility_service,
        spawn_ready_supervisor,
    };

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
    fn supervisor_that_stalls_after_partial_readiness_is_stopped() {
        let root =
            nix::unistd::mkdtemp(&std::env::temp_dir().join("waldo-supervisor-XXXXXX")).unwrap();
        let directory = root.join("desktop");
        let pid_file = root.join("pid");
        let mut command = Command::new("sh");
        command
            .args([
                "-c",
                r#"printf '%s' "$$" > "$1"; printf rea; exec sleep 20"#,
                "_",
            ])
            .arg(&pid_file);
        let start = Instant::now();
        let error = spawn_ready_supervisor(&mut command, &directory, Duration::from_millis(250))
            .unwrap_err();

        assert!(
            error
                .to_string()
                .contains("timed out waiting for readiness")
        );
        let pid = fs::read_to_string(pid_file)
            .unwrap()
            .parse::<i32>()
            .unwrap();
        assert_eq!(
            nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None),
            Err(nix::errno::Errno::ESRCH),
        );
        assert!(!directory.exists());
        assert!(start.elapsed() < Duration::from_secs(5));

        // On a retry the real supervisor can take the same directory and
        // clean it up on EOF during its readiness handshake.
        let mut retry = Command::new("sh");
        let script = format!(
            "printf() {{ command printf rea; }}\n{}",
            include_str!("supervise.sh").replacen("    exit $?", "    : > \"$1\"\n    exit $?", 1,)
        );
        retry
            .args(["-c", &script, "_"])
            .arg(&directory)
            .arg("unused.scope")
            .arg(root.join("cleaned-on-eof"));
        let _ =
            spawn_ready_supervisor(&mut retry, &directory, Duration::from_millis(250)).unwrap_err();
        assert!(!directory.exists());
        assert!(root.join("cleaned-on-eof").exists());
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
