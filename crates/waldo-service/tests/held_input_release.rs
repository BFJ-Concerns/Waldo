//! A desktop's backends are restored in one place, under the controller's
//! grant.
//!
//! Restoring a desktop — releasing held input, tearing down its virtual
//! devices, putting preserved state back — interrupts whoever is driving it.
//! `Desktop::release_held_input` is the one call that does it, and it takes
//! the `SessionCleanup` the controller granted for that desktop's lease.

use std::{fs, path::Path};

const RESTORE_REFERENCES: [&str; 4] = [
    ".release_all",
    "::release_all",
    ".release_for_lease_end",
    "::release_for_lease_end",
];

/// The executor forwards cleanup to each of its backends and tests that it does.
const COMBINED_EXECUTOR: &str = "src/executor.rs";

#[test]
fn only_the_granted_release_restores_a_desktops_backends() {
    let desktop = Path::new("src/desktop.rs");
    let source = fs::read_to_string(desktop).unwrap();
    let (before, method) = source
        .split_once("    pub(crate) fn release_held_input(")
        .unwrap();
    let (method, after) = method.split_once("\n    }").unwrap();

    assert_eq!(
        method
            .matches("self.executor.release_for_lease_end()")
            .count(),
        1,
        "Desktop::release_held_input must call the lease-end executor once"
    );
    assert_eq!(
        restore_references(method),
        1,
        "only one restore call is granted"
    );
    assert_eq!(
        restore_references(before) + restore_references(after),
        0,
        "desktop.rs may restore backends only in Desktop::release_held_input"
    );

    let mut directories = vec![Path::new("src").to_path_buf()];
    let mut unexpected = Vec::new();
    while let Some(directory) = directories.pop() {
        for entry in fs::read_dir(directory).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                directories.push(path);
            } else if path.extension().is_some_and(|extension| extension == "rs")
                && path != desktop
                && path != Path::new(COMBINED_EXECUTOR)
            {
                let source = fs::read_to_string(&path)
                    .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()));
                if restore_references(&source) > 0 {
                    unexpected.push(path);
                }
            }
        }
    }
    assert!(
        unexpected.is_empty(),
        "these sources restore a desktop's backends without the controller's grant; \
         call Desktop::release_held_input with a SessionCleanup instead: {unexpected:?}"
    );
}

fn restore_references(source: &str) -> usize {
    RESTORE_REFERENCES
        .iter()
        .map(|reference| source.matches(reference).count())
        .sum()
}
