//! `waldo permission`, run as the binary a person runs, with no controller.

use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

fn waldo(config_home: &Path, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_waldo"))
        .arg("permission")
        .args(arguments)
        .env("XDG_CONFIG_HOME", config_home)
        .env_remove("XDG_RUNTIME_DIR")
        .env_remove("WALDO_SOCKET_PATH")
        .output()
        .unwrap()
}

fn says(config_home: &Path, arguments: &[&str]) -> String {
    let output = waldo(config_home, arguments);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn a_person_sees_gives_and_takes_back_what_agents_may_use() {
    let config_home =
        std::env::temp_dir().join(format!("waldo-cli-permission-{}", std::process::id()));
    let kept = config_home.join("waldo/permissions/live-desktop");
    let asked = "Agents need your yes before they look at and work on your desktop, windows you are signed in to included.";
    let allowed = "Without asking, agents may look at and work on your desktop, windows you are signed in to included.";
    let accounts = "Agents need your yes before they use your saved passwords";

    let at_first = says(&config_home, &[]);
    assert!(at_first.contains(asked), "{at_first}");
    assert!(at_first.contains(accounts), "{at_first}");
    assert!(!config_home.exists(), "looking changed something");

    let given = says(&config_home, &["live-desktop", "always"]);
    assert!(given.contains(allowed), "{given}");
    assert!(given.contains(accounts), "{given}");
    assert!(kept.is_file());

    let taken_back = says(&config_home, &["live-desktop", "ask"]);
    assert!(taken_back.contains(asked), "{taken_back}");
    assert!(!kept.exists());

    // The other permission is given and taken back by itself.
    says(&config_home, &["live-desktop", "always"]);
    let kept_accounts = kept.with_file_name("accounts");
    says(&config_home, &["accounts", "always"]);
    assert!(kept_accounts.is_file());
    says(&config_home, &["accounts", "ask"]);
    assert!(!kept_accounts.exists());
    assert!(kept.is_file(), "the wrong one was taken back");
    says(&config_home, &["live-desktop", "ask"]);

    for incomplete in [&["live-desktop"][..], &["always"], &["live-desktop", "yes"]] {
        assert_eq!(waldo(&config_home, incomplete).status.code(), Some(2));
    }

    // A directory where the permission's file would be cannot be taken back,
    // and the person is told which.
    fs::create_dir_all(&kept).unwrap();
    let refused = waldo(&config_home, &["live-desktop", "ask"]);
    assert_eq!(refused.status.code(), Some(1));
    let message = String::from_utf8(refused.stderr).unwrap();
    assert!(message.contains(kept.to_str().unwrap()), "{message}");

    fs::remove_dir_all(config_home).unwrap();
}

/// On a full disk the file can be made and not written.
#[test]
fn a_permission_that_could_not_be_written_is_not_given() {
    let config_home =
        std::env::temp_dir().join(format!("waldo-cli-unwritten-{}", std::process::id()));
    let permissions = config_home.join("waldo/permissions");

    // Past a file size limit a write fails as it does on a full disk, once
    // the signal that would end the program is ignored.
    let refused = Command::new("sh")
        .args(["-c", "trap '' XFSZ; ulimit -f 0; exec \"$0\" \"$@\""])
        .args([
            env!("CARGO_BIN_EXE_waldo"),
            "permission",
            "live-desktop",
            "always",
        ])
        .env("XDG_CONFIG_HOME", &config_home)
        .output()
        .unwrap();
    assert_eq!(refused.status.code(), Some(1), "{refused:?}");
    let message = String::from_utf8(refused.stderr).unwrap();
    assert!(message.contains("permissions/live-desktop"), "{message}");

    assert_eq!(fs::read_dir(&permissions).unwrap().count(), 0);
    let now = says(&config_home, &[]);
    assert!(now.contains("need your yes before they look at"), "{now}");
    fs::remove_dir_all(config_home).unwrap();
}
