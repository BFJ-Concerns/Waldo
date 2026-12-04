//! Run the gate's session tests on a disposable desktop.
use std::{
    env,
    error::Error,
    path::PathBuf,
    process::{Command, ExitCode},
};

use waldo_private_desktop::{DesktopSpec, PrivateDesktop};

fn run() -> Result<bool, Box<dyn Error>> {
    let mut args = env::args_os().skip(1);
    let directory = PathBuf::from(args.next().ok_or("expected a runtime directory")?);
    let program = args.next().ok_or("expected a command")?;

    let desktop = PrivateDesktop::start(&DesktopSpec::in_directory(directory))?;
    let mut environment = desktop.launch_environment();
    // The test runner needs its usual build tools and systemd user manager.
    // The absolute Wayland socket and explicit session bus still point at
    // the disposable desktop.
    environment.set.remove("HOME");
    environment.set.remove("XDG_RUNTIME_DIR");
    let mut command = Command::new(program);
    command.args(args).envs(environment.set);
    for name in environment.unset {
        command.env_remove(name);
    }

    let status = command.status();
    if let Some(reason) = desktop.end() {
        eprintln!("Could not end the gate desktop: {reason}");
        return Ok(false);
    }
    Ok(status?.success())
}

fn main() -> ExitCode {
    match run() {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(error) => {
            eprintln!("Gate session: {error}");
            ExitCode::FAILURE
        }
    }
}
