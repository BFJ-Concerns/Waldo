use std::{
    fs::{self, File},
    io::{self, BufRead, BufReader, Write},
    os::unix::{fs::FileTypeExt, net::UnixStream},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Output, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use crate::{
    DesktopSpec, FOREIGN_DESKTOP_VARIABLES, StartError, USER_DIRECTORY_OVERRIDES, display,
};
use niri_ipc::{Reply, Response};
use waldo_endpoints::DesktopEndpoints;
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
static NEXT_SCOPE: AtomicU64 = AtomicU64::new(1);

#[derive(Debug)]
pub(super) struct Runtime {
    directory: PathBuf,
    scope: String,
    children: Vec<Child>,
    supervisor: Option<(Child, ChildStdin)>,
}

impl Runtime {
    pub(super) fn start(spec: &DesktopSpec) -> Result<(Self, DesktopEndpoints), StartError> {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let mut runtime = Self {
            directory: spec.directory.clone(),
            scope: format!(
                "waldo-desktop-{}-{nonce:x}-{}.scope",
                std::process::id(),
                NEXT_SCOPE.fetch_add(1, Ordering::Relaxed)
            ),
            children: Vec::new(),
            supervisor: None,
        };
        let endpoints = runtime.start_processes(spec)?;
        Ok((runtime, endpoints))
    }

    fn start_processes(&mut self, spec: &DesktopSpec) -> Result<DesktopEndpoints, StartError> {
        let authority = self.directory.join("Xauthority");
        let display_file = self.directory.join("display");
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
            .args([
                "Xvfb",
                "-displayfd",
                "1",
                "-screen",
                "0",
                &format!("{}x{}x24", spec.output_width, spec.output_height),
                "-nolisten",
                "tcp",
                "-auth",
            ])
            .arg(&authority);
        // systemd-run needs the user's runtime directory to reach its
        // manager. Xvfb uses no session bus or Wayland connection.
        for name in ["WAYLAND_DISPLAY", "NIRI_SOCKET"]
            .into_iter()
            .chain(FOREIGN_DESKTOP_VARIABLES.iter().copied())
        {
            supervisor.env_remove(name);
        }
        let mut child = supervisor
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|error| process_error("desktop supervisor", error))?;
        let keep_open = child.stdin.take().expect("spawned with piped stdin");
        let mut ready = BufReader::new(child.stdout.take().expect("spawned with piped stdout"));
        self.supervisor = Some((child, keep_open));
        let mut line = String::new();
        ready
            .read_line(&mut line)
            .map_err(|error| process_error("desktop supervisor", error))?;
        if line != "ready\n" {
            return Err(process_error(
                "desktop supervisor",
                "could not create the runtime directory",
            ));
        }
        fs::create_dir(self.directory.join("home"))
            .map_err(|error| process_error("runtime directory", error))?;
        let cookie =
            display::write_authority(&authority).map_err(|error| process_error("Xvfb", error))?;
        self.supervisor
            .as_mut()
            .unwrap()
            .1
            .write_all(b"start\n")
            .map_err(|error| process_error("desktop supervisor", error))?;

        let display = self.wait_for("Xvfb", |_| {
            fs::read_to_string(&display_file)
                .ok()?
                .strip_suffix('\n')?
                .parse::<u32>()
                .ok()
        })?;

        let config = self.directory.join("niri.kdl");
        fs::write(&config, NIRI_CONFIG).map_err(|error| process_error("niri", error))?;
        let mut niri = self.scoped_command("niri");
        niri.arg("--config")
            .arg(config)
            .env("DISPLAY", format!(":{display}"))
            .env("XAUTHORITY", authority)
            .env("WINIT_UNIX_BACKEND", "x11")
            .env("WINIT_X11_SCALE_FACTOR", "1");
        self.spawn_scoped(niri, "niri")?;
        let (wayland, ipc) = self.wait_for("niri", |runtime| {
            let wayland = runtime.socket("wayland-", "")?;
            let ipc = runtime.socket("niri.", ".sock")?;
            output_geometry(&ipc).map(|_| (wayland, ipc))
        })?;
        display::resize_compositor_window(display, cookie, spec)
            .map_err(|error| process_error("niri", error))?;
        self.wait_for("niri", |_| {
            (output_geometry(&ipc)? == (spec.output_width, spec.output_height, 1.0)).then_some(())
        })?;

        // The bus and the services it activates inherit only the private
        // Wayland display. They never receive the X display behind Niri.
        let address_file = self.directory.join("bus-address");
        let mut bus = self.scoped_command("dbus-daemon");
        bus.args([
            "--session",
            "--nofork",
            "--address=unix:runtime=yes",
            "--print-address",
        ])
        .env("WAYLAND_DISPLAY", &wayland)
        .env("NIRI_SOCKET", &ipc)
        // dbus-broker would delegate registry activation to the user's
        // systemd. Keep activation inside this desktop's scope.
        .env("ATSPI_DBUS_IMPLEMENTATION", "dbus-daemon")
        .stdout(File::create(&address_file).map_err(|error| process_error("dbus-daemon", error))?);
        self.spawn_scoped(bus, "dbus-daemon")?;
        let bus = self.wait_for("dbus-daemon", |_| {
            let address = fs::read_to_string(&address_file).ok()?;
            address
                .strip_suffix('\n')
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        })?;
        check_accessibility(&bus).map_err(|error| process_error("accessibility bus", error))?;
        Ok(DesktopEndpoints::new(wayland, ipc, bus))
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

    fn spawn_scoped(
        &mut self,
        mut command: Command,
        program: &'static str,
    ) -> Result<(), StartError> {
        let mut child = command
            .stdin(Stdio::piped())
            .stderr(self.log_file(program)?)
            .spawn()
            .map_err(|error| process_error(program, error))?;
        let mut gate = child.stdin.take().expect("spawned with piped stdin");
        let pid = child.id();
        self.children.push(child);
        self.attach(pid)
            .and_then(|()| gate.write_all(b"start\n"))
            .map_err(|error| process_error(program, error))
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
        mut probe: impl FnMut(&Self) -> Option<T>,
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
            for child in &mut self.children {
                if let Some(status) = child
                    .try_wait()
                    .map_err(|error| process_error(program, error))?
                {
                    return Err(process_error(
                        program,
                        format!("desktop process exited with {status}"),
                    ));
                }
            }
            if let Some(value) = probe(self) {
                return Ok(value);
            }
            if self.directory.join("Xvfb-exit").exists() {
                let log = fs::read_to_string(self.directory.join("Xvfb.log")).unwrap_or_default();
                return Err(process_error(
                    "Xvfb",
                    format!("display process exited: {}", log.trim()),
                ));
            }
            if Instant::now() >= deadline {
                let log = fs::read_to_string(self.directory.join(format!("{program}.log")))
                    .unwrap_or_default();
                return Err(process_error(
                    program,
                    format!("timed out waiting for readiness: {}", log.trim()),
                ));
            }
            thread::sleep(Duration::from_millis(25));
        }
    }

    pub(super) fn end(mut self) -> Option<String> {
        self.close()
    }

    fn close(&mut self) -> Option<String> {
        let (mut supervisor, keep_open) = self.supervisor.take()?;
        drop(keep_open);
        let stopped = supervisor.wait();
        let limitation = match stopped {
            Ok(status) if status.success() => None,
            Ok(status) => Some(format!(
                "the private desktop's supervisor exited with {status}"
            )),
            Err(error) => Some(format!(
                "could not wait for the private desktop's supervisor: {error}"
            )),
        };
        for child in &mut self.children {
            if limitation.is_some() {
                let _ = child.kill();
            }
            let _ = child.wait();
        }
        limitation
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        if let Some(error) = self.close() {
            eprintln!("Waldo private desktop cleanup: {error}");
        }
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

fn output_geometry(ipc: &Path) -> Option<(u32, u32, f64)> {
    let mut stream = UnixStream::connect(ipc).ok()?;
    let timeout = Some(Duration::from_millis(250));
    stream.set_read_timeout(timeout).ok()?;
    stream.set_write_timeout(timeout).ok()?;
    stream.write_all(b"\"Outputs\"\n").ok()?;
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).ok()?;
    let Ok(Response::Outputs(outputs)) = serde_json::from_str::<Reply>(&line).ok()? else {
        return None;
    };
    let logical = outputs.values().find_map(|output| output.logical)?;
    Some((logical.width, logical.height, logical.scale))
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
    use std::process::Command;

    use super::NIRI_CONFIG;

    #[test]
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
        // half-width windows. Checked wherever Niri is installed.
        let Ok(validated) = validated else {
            eprintln!("Niri is not installed; the configuration was not checked");
            return;
        };
        assert!(
            validated.status.success(),
            "niri rejected the nested desktop's configuration: {}",
            String::from_utf8_lossy(&validated.stderr)
        );
    }
}
