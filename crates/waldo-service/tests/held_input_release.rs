//! A desktop's backends are restored in one place, under the controller's
//! grant.
//!
//! Restoring a desktop — releasing held input, tearing down its virtual
//! devices, putting preserved state back — interrupts whoever is driving it.
//! `Desktop::release_held_input` is the one call that does it, and it takes
//! the `SessionCleanup` the controller granted for that desktop's lease, so
//! no request path can restore a desktop it holds no lease on. This test
//! holds the service's sources to that: a path that reaches an executor's
//! `release_all` any other way fails it.

use std::{fs, path::Path};

const RESTORE_CALL: &str = ".release_all()";

/// Where the service restores a desktop's backends.
const GRANTED_RELEASE: &str = "desktop.rs";

/// The service's executor, which passes the call on to each backend it
/// combines and tests that it does.
const COMBINED_EXECUTOR: &str = "executor.rs";

#[test]
fn only_the_granted_release_restores_a_desktops_backends() {
    let sources = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut unexpected = Vec::new();
    let mut granted_calls = 0;
    for entry in fs::read_dir(&sources).expect("the service crate has a src directory") {
        let path = entry.expect("a readable directory entry").path();
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .expect("a UTF-8 source file name")
            .to_owned();
        if name == COMBINED_EXECUTOR {
            continue;
        }
        let text = fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()));
        let calls = text.matches(RESTORE_CALL).count();
        if name == GRANTED_RELEASE {
            granted_calls = calls;
        } else if calls > 0 {
            unexpected.push(name);
        }
    }
    assert!(
        unexpected.is_empty(),
        "these sources restore a desktop's backends without the controller's grant; \
         call Desktop::release_held_input with a SessionCleanup instead: {unexpected:?}"
    );
    assert_eq!(
        granted_calls, 1,
        "{GRANTED_RELEASE} restores a desktop's backends in Desktop::release_held_input and nowhere else"
    );
}
