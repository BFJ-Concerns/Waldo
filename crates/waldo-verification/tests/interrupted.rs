//! What a verifier that is sent a signal does with what it started.

use std::{
    fs,
    os::unix::{fs::PermissionsExt, process::ExitStatusExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use nix::{
    sys::signal::{Signal, kill},
    unistd::Pid,
};
use waldo_verification::PrivateRoot;

fn script(path: &Path, body: &str) -> PathBuf {
    fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    path.to_owned()
}

fn wait_for(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !path.exists() {
        assert!(Instant::now() < deadline, "{} never came", path.display());
        thread::sleep(Duration::from_millis(20));
    }
}

/// Stand-ins for the controller and the MCP server, so this needs no desktop:
/// the controller takes a while to give back what it holds, and the server
/// never answers.
#[test]
fn an_interrupted_run_lets_its_controller_give_back_what_it_held() {
    let root = PrivateRoot::create_scratch("vi").unwrap();
    let path = |name: &str| root.path().join(name);
    let temporary = root.create_directory("t").unwrap();
    let waldod = script(
        &path("waldod"),
        &format!(
            "trap 'sleep 1; : > {0}/released; exit 0' TERM\n: > \"$2\"\nwhile :; do sleep 0.1; done",
            root.path().display()
        ),
    );
    let mcp = script(
        &path("waldo-mcp"),
        &format!(
            "echo $$ > {0}/mcp.new; mv {0}/mcp.new {0}/mcp\nexec sleep 60",
            root.path().display()
        ),
    );
    for (signal, status) in [(Signal::SIGTERM, 143), (Signal::SIGINT, 130)] {
        let mut verifier = Command::new(env!("CARGO_BIN_EXE_waldo-verification"))
            .arg("outside-in")
            .arg(path(&format!("evidence-{status}")))
            .args([Path::new("--waldod"), &waldod, Path::new("--mcp"), &mcp])
            .args([Path::new("--fixture"), &waldod])
            .env("TMPDIR", &temporary)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        wait_for(&path("mcp"));
        let server: i32 = fs::read_to_string(path("mcp"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        kill(Pid::from_raw(verifier.id() as i32), signal).unwrap();
        let ended = verifier.wait().unwrap();

        assert_eq!((ended.code(), ended.signal()), (Some(status), None));
        assert!(
            path("released").exists(),
            "the controller was killed before it had given anything back"
        );
        assert!(
            kill(Pid::from_raw(server), None).is_err(),
            "the server runs"
        );
        let left: Vec<_> = fs::read_dir(&temporary).unwrap().collect();
        assert!(left.is_empty(), "left behind: {left:?}");
        fs::remove_file(path("released")).unwrap();
        fs::remove_file(path("mcp")).unwrap();
    }
}
