//! No backend finds its desktop through the process environment.
//!
//! The environment names the live desktop. A backend that reads it — a
//! Wayland connection made from `WAYLAND_DISPLAY`, a Niri socket found
//! through `NIRI_SOCKET`, the session bus the D-Bus library looks up — acts
//! on the operator's desktop whichever desktop it was built for, so driving
//! a private desktop would move the operator's pointer or replace their
//! clipboard. Every backend takes the `DesktopEndpoints` of the desktop it
//! serves instead; this test holds the runtime sources to that.

use std::{collections::BTreeSet, fs, path::Path};

/// Calls and names that reach a desktop through the process environment.
/// `wl_clipboard_rs` is here whole: its public functions connect to the
/// compositor the environment names and take no other.
const AMBIENT_REACHES: &[&str] = &[
    "from_process_environment",
    "connect_to_env",
    "Socket::connect()",
    "Connection::session()",
    "SOCKET_PATH_ENV",
    "\"NIRI_SOCKET\"",
    "\"WAYLAND_DISPLAY\"",
    "\"DBUS_SESSION_BUS_ADDRESS\"",
    "wl_clipboard_rs",
];

/// Sources that still reach their desktop through the process environment,
/// and so can serve the live desktop only. A source leaves this list in the
/// change that gives it the endpoints of the desktop it serves; while any
/// remain, the service refuses to connect backends to a private desktop.
const STILL_AMBIENT: &[&str] = &[
    "waldo-accessibility/src/lib.rs",
    "waldo-clipboard/src/lib.rs",
    "waldo-clipboard/src/stable_offer.rs",
    "waldo-niri/src/action.rs",
    "waldo-screencopy/src/capture.rs",
    "waldo-virtual-keyboard/src/wayland.rs",
    "waldo-virtual-pointer/src/lib.rs",
];

/// The one source that reads the process environment by design: where the
/// service describes the live desktop it was started in.
const LIVE_DESKTOP_SOURCE: &str = "waldo-service/src/desktop.rs";

/// The crates whose sources serve a desktop from inside the controller.
/// This crate is where the environment is read; the private-desktop crate
/// names the session variables only to set them for the programs it starts;
/// and the verification crate is a harness that starts sessions of its own.
fn scanned(crate_name: &str) -> bool {
    !matches!(
        crate_name,
        "waldo-endpoints" | "waldo-private-desktop" | "waldo-verification"
    )
}

fn rust_sources(directory: &Path, sources: &mut Vec<std::path::PathBuf>) {
    let entries = fs::read_dir(directory)
        .unwrap_or_else(|error| panic!("cannot read {}: {error}", directory.display()));
    for entry in entries {
        let path = entry.expect("source entry").path();
        if path.is_dir() {
            rust_sources(&path, sources);
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            sources.push(path);
        }
    }
}

/// The shipped part of a source: everything before its first unit-test
/// module, whose session guards read the environment on purpose.
fn shipped(text: &str) -> &str {
    text.split("#[cfg(test)]\nmod ").next().unwrap_or(text)
}

#[test]
fn only_the_listed_sources_reach_a_desktop_through_the_process_environment() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("this crate lives in crates/");
    let mut ambient = BTreeSet::new();
    for entry in fs::read_dir(crates).expect("crates/ is readable") {
        let crate_directory = entry.expect("crate entry").path();
        let crate_name = crate_directory
            .file_name()
            .and_then(|name| name.to_str())
            .expect("crate directories have UTF-8 names")
            .to_owned();
        if !scanned(&crate_name) {
            continue;
        }
        let mut sources = Vec::new();
        rust_sources(&crate_directory.join("src"), &mut sources);
        for source in sources {
            let text = fs::read_to_string(&source)
                .unwrap_or_else(|error| panic!("cannot read {}: {error}", source.display()));
            if AMBIENT_REACHES
                .iter()
                .any(|reach| shipped(&text).contains(reach))
            {
                let relative = source
                    .strip_prefix(crates)
                    .expect("source is under crates/");
                ambient.insert(relative.to_str().expect("UTF-8 source path").to_owned());
            }
        }
    }

    assert!(
        ambient.remove(LIVE_DESKTOP_SOURCE),
        "{LIVE_DESKTOP_SOURCE} is where the live desktop's endpoints are read"
    );
    let listed: BTreeSet<String> = STILL_AMBIENT
        .iter()
        .map(|path| (*path).to_owned())
        .collect();
    let unlisted: Vec<_> = ambient.difference(&listed).collect();
    assert!(
        unlisted.is_empty(),
        "these sources reach a desktop through the process environment; give them \
         the DesktopEndpoints of the desktop they serve: {unlisted:#?}"
    );
    let converted: Vec<_> = listed.difference(&ambient).collect();
    assert!(
        converted.is_empty(),
        "these sources no longer read the process environment; remove them from \
         STILL_AMBIENT: {converted:#?}"
    );
}
