//! `waldo` as an installation holds it: a binary with the installer's record
//! beside it, run from a shell that knows nothing of how Waldo was installed.

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

struct Installed {
    root: PathBuf,
}

impl Installed {
    fn new(name: &str, record: &str) -> Self {
        // Beside the binary, since a link cannot reach another file system and
        // Cargo's directory for a test's files can be on one.
        let binary = Path::new(env!("CARGO_BIN_EXE_waldo"));
        let root = binary.with_file_name(format!("waldo-cli-{name}-{}", std::process::id()));
        fs::create_dir_all(root.join("bin")).unwrap();
        fs::create_dir_all(root.join("share/waldo")).unwrap();
        // A copy could not be run while a process another test is starting
        // still held it open for writing.
        fs::hard_link(binary, root.join("bin/waldo")).unwrap();
        let installed = Self { root };
        installed.record(record);
        installed
    }

    fn record(&self, record: &str) {
        fs::write(self.root.join("share/waldo/installation.json"), record).unwrap();
    }

    fn at(&self, path: &str) -> PathBuf {
        self.root.join(path)
    }

    fn run(&self, arguments: &[&str]) -> Output {
        self.command(arguments).output().unwrap()
    }

    /// The shell has a configuration home and a runtime directory of its own.
    fn command(&self, arguments: &[&str]) -> Command {
        let mut command = Command::new(self.at("bin/waldo"));
        command
            .args(arguments)
            .env("XDG_CONFIG_HOME", self.at("shell"))
            .env("XDG_RUNTIME_DIR", self.at("runtime"))
            .env_remove("WALDO_SOCKET_PATH");
        command
    }
}

impl Drop for Installed {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn give(config_home: &Path) -> PathBuf {
    let permissions = config_home.join("waldo/permissions");
    fs::create_dir_all(&permissions).unwrap();
    let given = permissions.join("live-desktop");
    fs::write(&given, "").unwrap();
    given
}

fn error(output: &Output) -> String {
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn a_yes_is_taken_back_where_the_installed_agents_look_for_it() {
    let installed = Installed::new("yes", "{}");
    let agents = installed.at("agents");
    installed.record(&format!(
        r#"{{"environment":{{"XDG_CONFIG_HOME":"{}"}}}}"#,
        agents.display()
    ));
    let given = give(&agents);
    let shells = give(&installed.at("shell"));

    let output = installed.run(&["permission", "live-desktop", "ask"]);

    assert!(output.status.success(), "{output:?}");
    assert!(!given.exists(), "the yes the agents go by still stands");
    assert!(shells.exists(), "a file no agent goes by was removed");
}

#[test]
fn the_controller_is_the_one_the_installation_serves() {
    let installed = Installed::new("socket", "{}");
    // A socket's path has a length limit that the build directory can pass.
    let served = std::env::temp_dir().join(format!("waldo-cli-served-{}", std::process::id()));

    // Nothing listens on any of them, so each error shows which was tried.
    installed.record(&format!(
        r#"{{"environment":{{"WALDO_SOCKET_PATH":"{}"}}}}"#,
        served.display()
    ));
    fs::write(&served, "").unwrap();
    let refused = error(&installed.run(&["desktops"]));
    assert!(refused.contains("refused"), "{refused}");

    let elsewhere = error(
        &installed
            .command(&["desktops"])
            .env("WALDO_SOCKET_PATH", served.with_extension("absent"))
            .output()
            .unwrap(),
    );
    fs::remove_file(&served).unwrap();
    assert!(elsewhere.contains("No such file"), "{elsewhere}");
}

#[test]
fn a_record_that_cannot_be_read_is_named_and_changes_nothing() {
    let installed = Installed::new("unreadable", "not JSON");
    let shells = give(&installed.at("shell"));

    let message = error(&installed.run(&["permission", "live-desktop", "ask"]));

    assert!(
        message.contains("share/waldo/installation.json"),
        "{message}"
    );
    assert!(shells.exists());
}

#[test]
fn it_says_which_release_it_is() {
    let output = Command::new(env!("CARGO_BIN_EXE_waldo"))
        .arg("--version")
        .output()
        .unwrap();
    assert!(output.status.success());
    let version = String::from_utf8(output.stdout).unwrap();
    assert!(
        version.starts_with(concat!("waldo ", env!("CARGO_PKG_VERSION"))),
        "{version}"
    );
}
