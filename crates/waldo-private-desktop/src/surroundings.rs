//! What a private desktop gives its programs so that each one opens its
//! window by its plain command, with nothing in front of it.
//!
//! - **Drawing.** The desktop's compositor draws in software, and still
//!   offers clients `zwp_linux_dmabuf_v1`, by which a program hands over a
//!   buffer in a graphics card's memory. It cannot say which card it reads
//!   from, so a program that takes up the offer picks one for itself. Where
//!   the compositor cannot map that card's buffer, as with NVIDIA's, it ends
//!   the connection and the program dies. Programs that ask EGL for a
//!   Wayland display are given Mesa's software renderer already. Chromium
//!   and Electron ask for the display of a card, and get the card.
//!   Here every one of them is given the software renderer.
//! - **Passwords.** In the desktop's new home no keyring exists, and a
//!   keyring service asked for one puts a prompt over the program. The
//!   desktop has a GNOME keyring that opens without asking, so a program
//!   can keep what it needs to until the desktop ends. Without GNOME
//!   Keyring it has none, and programs do as they do on such a machine.
//! - **Terms already accepted.** Chrome shows its terms before its first
//!   page. Where the operator's own Chrome is past them, so is Chrome here.

use std::{
    env, fs, io,
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
};

/// Variables that would have a program, or the compositor, draw by another
/// driver than the software renderer.
pub(super) const DRIVER_CHOICES: &[&str] = &[
    "GBM_BACKEND",
    "GALLIUM_DRIVER",
    "MESA_LOADER_DRIVER_OVERRIDE",
    "__GLX_VENDOR_LIBRARY_NAME",
];

/// Variables that lead a program to the operator's own keyring daemon.
pub(super) const FOREIGN_KEYRING_VARIABLES: &[&str] =
    &["GNOME_KEYRING_CONTROL", "GNOME_KEYRING_PID"];

/// Where libglvnd, which gives a program its EGL driver, looks for the
/// drivers installed, by default and on NixOS.
const EGL_VENDOR_DIRECTORIES: &str = "/etc/glvnd/egl_vendor.d:/usr/share/glvnd/egl_vendor.d:\
     /usr/local/share/glvnd/egl_vendor.d:/run/opengl-driver/share/glvnd/egl_vendor.d";

/// Chrome's profile directories, by release channel, under the
/// configuration home.
const CHROME_PROFILES: &[&str] = &[
    "google-chrome",
    "google-chrome-beta",
    "google-chrome-unstable",
    "google-chrome-canary",
];

/// The variables that say what kind of session this is and have programs
/// draw in software, whatever graphics card the machine has.
///
/// Mesa reads one switch for the displays it finds itself and another for
/// one given to it as a card, which is how Chromium asks. Only Mesa reads
/// them, so EGL is also held to Mesa on a machine with another maker's
/// driver. Vulkan is left as it is: NVIDIA's driver, whose EGL buffers fail
/// here, shows a Vulkan program's window.
pub(super) fn drawing() -> Vec<(&'static str, String)> {
    let mut variables = vec![
        ("XDG_SESSION_TYPE", "wayland".to_owned()),
        ("LIBGL_ALWAYS_SOFTWARE", "1".to_owned()),
        ("GBM_ALWAYS_SOFTWARE", "1".to_owned()),
    ];
    let directories = env::var_os("__EGL_VENDOR_LIBRARY_DIRS")
        .filter(|directories| !directories.is_empty())
        .unwrap_or_else(|| EGL_VENDOR_DIRECTORIES.into());
    if let Some(mesa) = mesa_egl(env::split_paths(&directories)) {
        variables.push((
            "__EGL_VENDOR_LIBRARY_FILENAMES",
            mesa.to_string_lossy().into_owned(),
        ));
    }
    variables
}

/// The file that names Mesa's EGL driver to libglvnd, where there is one.
fn mesa_egl(mut directories: impl Iterator<Item = PathBuf>) -> Option<PathBuf> {
    directories.find_map(|directory| {
        fs::read_dir(directory)
            .ok()?
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .find(|file| {
                fs::read(file)
                    .ok()
                    .and_then(|text| serde_json::from_slice::<serde_json::Value>(&text).ok())
                    .and_then(|vendor| {
                        let library = vendor.pointer("/ICD/library_path")?.as_str()?;
                        Some(library.contains("libEGL_mesa"))
                    })
                    .unwrap_or(false)
            })
    })
}

/// Puts in place what the desktop's session bus and programs read from its
/// runtime directory. The bus must not have started, since it reads its
/// services as it does.
pub(super) fn furnish(directory: &Path) -> io::Result<()> {
    let gnome_keyring = super::program_on_path("gnome-keyring-daemon");
    provide_keyring(directory, gnome_keyring)?;
    if let Some(operator) = operator_configuration() {
        carry_accepted_terms(&operator, &directory.join("home/.config"))?;
    }
    Ok(())
}

fn provide_keyring(directory: &Path, gnome_keyring: bool) -> io::Result<()> {
    // A session bus looks here before the machine's own services.
    let services = directory.join("dbus-1/services");
    create_private(&services)?;
    // Unlocking makes the keyring that is missing, under the password it is
    // given. Given nothing at all, the daemon would ask for one. A service that only fails takes the place
    // of any other keyring, which would ask.
    let command = if gnome_keyring {
        "/bin/sh -c \"echo | gnome-keyring-daemon --unlock --foreground --components=secrets\""
    } else {
        "/bin/false"
    };
    fs::write(
        services.join("org.freedesktop.secrets.service"),
        format!("[D-BUS Service]\nName=org.freedesktop.secrets\nExec={command}\n"),
    )?;
    // KDE programs ask for KDE's wallet, whose first use opens a wizard.
    let configuration = directory.join("home/.config");
    create_private(&configuration)?;
    fs::write(
        configuration.join("kwalletrc"),
        "[Wallet]\nEnabled=false\nFirst Use=false\n",
    )
}

fn operator_configuration() -> Option<PathBuf> {
    env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|directory| directory.is_absolute())
        .or_else(|| Some(PathBuf::from(env::var_os("HOME")?).join(".config")))
}

/// Marks Chrome as past its first run where the operator's own is. Nothing
/// of the operator's profile is read or copied: the mark is an empty file.
fn carry_accepted_terms(operator: &Path, desktop: &Path) -> io::Result<()> {
    for profile in CHROME_PROFILES {
        let mark = Path::new(profile).join("First Run");
        if operator.join(&mark).is_file() {
            create_private(&desktop.join(profile))?;
            fs::write(desktop.join(mark), "")?;
        }
    }
    Ok(())
}

fn create_private(directory: &Path) -> io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(directory)
}

#[cfg(test)]
mod tests {
    use std::{fs, path::PathBuf};

    use super::{carry_accepted_terms, mesa_egl, provide_keyring};

    struct Directory(PathBuf);

    impl Directory {
        fn new() -> Self {
            let template = std::env::temp_dir().join("waldo-surroundings-XXXXXX");
            Self(nix::unistd::mkdtemp(&template).unwrap())
        }
    }

    impl Drop for Directory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn mesa_is_found_among_the_machines_egl_drivers_by_the_library_it_names() {
        let root = Directory::new();
        let vendor = |library: &str| {
            format!(r#"{{"file_format_version": "1.0.0", "ICD": {{"library_path": "{library}"}}}}"#)
        };
        let nvidia = root.0.join("nvidia-only");
        let both = root.0.join("both");
        for directory in [&nvidia, &both] {
            fs::create_dir(directory).unwrap();
            fs::write(
                directory.join("10_nvidia.json"),
                vendor("libEGL_nvidia.so.0"),
            )
            .unwrap();
        }
        fs::write(both.join("20_broken.json"), "libEGL_mesa").unwrap();
        let mesa = both.join("50_other-name.json");
        fs::write(&mesa, vendor("/usr/lib/libEGL_mesa.so.0")).unwrap();

        let missing = root.0.join("missing");
        let found = mesa_egl([missing.clone(), nvidia.clone(), both].into_iter());
        assert_eq!(found, Some(mesa));
        assert_eq!(mesa_egl([missing, nvidia].into_iter()), None);
    }

    #[test]
    fn without_gnome_keyring_no_other_keyring_is_started() {
        let root = Directory::new();
        provide_keyring(&root.0, false).unwrap();
        let service = root
            .0
            .join("dbus-1/services/org.freedesktop.secrets.service");
        let service = fs::read_to_string(service).unwrap();
        assert!(service.contains("\nExec=/bin/false\n"), "{service}");
    }

    #[test]
    fn only_a_chrome_the_operator_has_used_is_past_its_terms() {
        let root = Directory::new();
        let operator = root.0.join("operator");
        let desktop = root.0.join("desktop");
        fs::create_dir_all(operator.join("google-chrome/Default")).unwrap();
        fs::create_dir_all(operator.join("google-chrome-beta")).unwrap();
        fs::write(operator.join("google-chrome/First Run"), "theirs").unwrap();
        fs::write(operator.join("google-chrome/Default/Cookies"), "theirs").unwrap();

        carry_accepted_terms(&operator, &desktop).unwrap();

        let carried: Vec<_> = fs::read_dir(desktop.join("google-chrome"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(carried, ["First Run"]);
        assert_eq!(
            fs::read(desktop.join("google-chrome/First Run")).unwrap(),
            b""
        );
        assert!(!desktop.join("google-chrome-beta").exists());
    }
}
