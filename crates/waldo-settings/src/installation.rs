//! What `install-local` recorded of the installation a program belongs to.
//!
//! The installer hands its own configuration home and overrides to the
//! service and to the agents' servers. A program started any other way, such
//! as `waldo` in a shell, has only that shell's environment, which can name
//! another configuration home: it would then change permissions no agent goes
//! by, and look for a controller nobody serves. So the installer writes the
//! same values to `share/waldo/installation.json` beside the `bin` directory
//! it installs into, and each program looks there first. One that was not
//! installed, such as a development build, finds no record and goes by its
//! environment alone.

use std::{
    collections::BTreeMap,
    env, fs, io,
    path::{Path, PathBuf},
};

use serde::Deserialize;

use crate::SettingsError;

#[derive(Debug)]
pub(crate) struct Installation {
    /// The record itself, for error messages.
    pub path: PathBuf,
    environment: BTreeMap<String, String>,
}

/// The part of the record the programs read; the rest is the uninstaller's.
#[derive(Deserialize)]
struct Record {
    environment: BTreeMap<String, String>,
}

impl Installation {
    /// The installation this process's executable belongs to, if any.
    pub(crate) fn of_this_program() -> Result<Option<Self>, SettingsError> {
        let program = env::current_exe().map_err(|error| SettingsError::UnreadableFile {
            path: "/proc/self/exe".into(),
            error,
        })?;
        Self::of(&program)
    }

    fn of(program: &Path) -> Result<Option<Self>, SettingsError> {
        let Some(root) = program.parent().and_then(Path::parent) else {
            return Ok(None);
        };
        let path = root.join("share/waldo/installation.json");
        let contents = match fs::read_to_string(&path) {
            Ok(contents) => contents,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(SettingsError::UnreadableFile { path, error }),
        };
        match serde_json::from_str::<Record>(&contents) {
            Ok(Record { environment }) => Ok(Some(Self { path, environment })),
            Err(error) => Err(SettingsError::UnreadableFile {
                path,
                error: error.into(),
            }),
        }
    }

    /// The configuration home the installation's agents and service use.
    pub(crate) fn config_home(&self) -> Option<&str> {
        self.environment.get("XDG_CONFIG_HOME").map(String::as_str)
    }

    pub(crate) fn environment(&self) -> impl Iterator<Item = (&str, &str)> {
        self.environment
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
    }
}
