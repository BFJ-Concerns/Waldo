//! What agents may use of the person's own without asking each time.
//!
//! An agent asks before it looks at or works on the person's live desktop,
//! and before it uses their passwords or signs in as them.
//! A person who answers "always" is not asked again, and that answer is kept
//! here: one file for each thing permitted, in
//! `${XDG_CONFIG_HOME:-$HOME/.config}/waldo/permissions`. The file being there
//! is the permission, whatever it holds, so taking one back is deleting it,
//! nothing in it can be malformed, and one person's change never overwrites
//! another program's. It is looked for each time it matters, so a permission
//! taken back holds for the next request of an agent already running.

use std::{
    fs,
    io::{self, Write as _},
    os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _},
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use crate::{SettingsError, config_directory, installation::Installation};

/// Something of the person's an agent needs their permission to use.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Permission {
    /// Looking at and working on the live desktop, everything open there
    /// included.
    LiveDesktop,
    /// Using the person's saved passwords and profiles, signing in as them, and
    /// using what is signed in as them on a private desktop. What is signed in
    /// on the live desktop comes under that.
    Accounts,
}

impl Permission {
    const fn file_name(self) -> &'static str {
        match self {
            Self::LiveDesktop => "live-desktop",
            Self::Accounts => "accounts",
        }
    }

    /// What the file says to a person who comes across it.
    const fn explanation(self) -> &'static str {
        match self {
            Self::LiveDesktop => {
                "While this file exists, agents using Waldo may look at and work on your\ndesktop without asking you. Delete it, or run\n`waldo permission live-desktop ask`, to be asked again.\n"
            }
            Self::Accounts => {
                "While this file exists, agents using Waldo may use your saved passwords, sign\nin to anything as you and open programs with your own profile, on any desktop,\nand use accounts of yours already signed in on a private desktop, without\nasking you. Delete it, or run\n`waldo permission accounts ask`, to be asked again.\n"
            }
        }
    }
}

/// The permissions given for good, on disk.
#[derive(Clone, Debug)]
pub struct StandingPermissions {
    /// `None` where no configuration home can be found: nothing is then
    /// permitted for good, and nothing can be.
    directory: Option<PathBuf>,
}

impl StandingPermissions {
    /// The permissions beside this process's settings file, which are the
    /// ones every agent of the same installation goes by.
    pub fn load() -> Result<Self, SettingsError> {
        let installation = Installation::of_this_program()?;
        Ok(Self {
            directory: config_directory(installation.as_ref())
                .map(|directory| directory.join("permissions")),
        })
    }

    /// The permissions kept in `directory`, which need not exist yet.
    pub fn in_directory(directory: impl Into<PathBuf>) -> Self {
        Self {
            directory: Some(directory.into()),
        }
    }

    /// No permission, and nowhere to keep one.
    pub const fn none() -> Self {
        Self { directory: None }
    }

    /// Whether the person has given this permission for good.
    pub fn is_given(&self, permission: Permission) -> io::Result<bool> {
        let Some(file) = self.file(permission) else {
            return Ok(false);
        };
        file.try_exists().map_err(|error| at(&file, &error))
    }

    /// Keeps this permission until it is taken back. The file takes its name
    /// only once it is whole, so one that could not be written permits nothing.
    pub fn give(&self, permission: Permission) -> io::Result<()> {
        let file = self.file(permission).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "neither XDG_CONFIG_HOME nor HOME names a directory to keep it in",
            )
        })?;
        if let Some(directory) = &self.directory {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(directory)
                .map_err(|error| at(directory, &error))?;
        }
        // Two of this process's own writing at once would name one file.
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let unfinished = file.with_file_name(format!(
            ".{}.{}-{}",
            permission.file_name(),
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&unfinished)
            .and_then(|mut opened| opened.write_all(permission.explanation().as_bytes()))
            .and_then(|()| fs::rename(&unfinished, &file))
            .map_err(|error| {
                // What is left of it permits nothing.
                let _ = fs::remove_file(&unfinished);
                at(&file, &error)
            })
    }

    /// Takes this permission back. One never given is already so.
    pub fn take_back(&self, permission: Permission) -> io::Result<()> {
        let Some(file) = self.file(permission) else {
            return Ok(());
        };
        match fs::remove_file(&file) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(at(&file, &error)),
            _ => Ok(()),
        }
    }

    fn file(&self, permission: Permission) -> Option<PathBuf> {
        self.directory
            .as_ref()
            .map(|directory| directory.join(permission.file_name()))
    }
}

/// Names the path in an error the operating system gives without one.
fn at(path: &std::path::Path, error: &io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{}: {error}", path.display()))
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        os::unix::fs::PermissionsExt as _,
        path::PathBuf,
        sync::atomic::{AtomicU32, Ordering},
    };

    use super::{Permission, StandingPermissions};

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let path = std::env::temp_dir().join(format!(
                "waldo-permission-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_permission_holds_from_when_it_is_given_until_it_is_taken_back() {
        let scratch = Scratch::new();
        let directory = scratch.0.join("waldo/permissions");
        let permissions = StandingPermissions::in_directory(&directory);
        // Another process's view of the same directory.
        let elsewhere = StandingPermissions::in_directory(&directory);

        assert!(!permissions.is_given(Permission::LiveDesktop).unwrap());
        permissions.take_back(Permission::LiveDesktop).unwrap();

        permissions.give(Permission::LiveDesktop).unwrap();
        permissions.give(Permission::LiveDesktop).unwrap();
        assert!(elsewhere.is_given(Permission::LiveDesktop).unwrap());
        assert!(!elsewhere.is_given(Permission::Accounts).unwrap());

        elsewhere.take_back(Permission::LiveDesktop).unwrap();
        assert!(!permissions.is_given(Permission::LiveDesktop).unwrap());
    }

    #[test]
    fn what_is_kept_is_the_persons_alone_and_says_how_to_undo_it() {
        let scratch = Scratch::new();
        let directory = scratch.0.join("permissions");
        let permissions = StandingPermissions::in_directory(&directory);
        for (permission, file) in [
            (Permission::LiveDesktop, "live-desktop"),
            (Permission::Accounts, "accounts"),
        ] {
            permissions.give(permission).unwrap();
            let path = directory.join(file);
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
            let text = fs::read_to_string(&path).unwrap();
            assert!(
                text.contains(&format!("waldo permission {file} ask")),
                "{text}"
            );
        }
        assert_eq!(
            fs::metadata(&directory).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }

    #[test]
    fn a_directory_that_cannot_be_read_or_written_is_an_error_naming_it() {
        let scratch = Scratch::new();
        let blocked = scratch.0.join("a-file");
        fs::write(&blocked, "").unwrap();
        let permissions = StandingPermissions::in_directory(&blocked);

        for error in [
            permissions.is_given(Permission::Accounts).unwrap_err(),
            permissions.give(Permission::Accounts).unwrap_err(),
            permissions.take_back(Permission::Accounts).unwrap_err(),
        ] {
            assert!(error.to_string().contains("a-file"), "{error}");
        }
    }

    #[test]
    fn with_nowhere_to_keep_one_nothing_is_permitted_for_good() {
        let permissions = StandingPermissions::none();
        assert!(!permissions.is_given(Permission::LiveDesktop).unwrap());
        assert!(permissions.give(Permission::LiveDesktop).is_err());
        permissions.take_back(Permission::LiveDesktop).unwrap();
    }
}
