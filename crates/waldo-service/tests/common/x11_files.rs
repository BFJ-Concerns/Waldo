use std::{
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};
use waldo_endpoints::DesktopEndpoints;

pub struct X11File {
    pub path: PathBuf,
    identity: (u64, u64, i64, i64),
}

impl X11File {
    pub fn for_desktop(endpoints: &DesktopEndpoints) -> Vec<Self> {
        // A busy Niri can miss the deadline of one query.
        let deadline = Instant::now() + Duration::from_secs(30);
        let display = loop {
            match endpoints.niri_x11_display() {
                Ok(display) => break display,
                Err(error) => assert!(Instant::now() < deadline, "query the nested Niri: {error}"),
            }
            thread::sleep(Duration::from_millis(50));
        };
        if std::env::var("WALDO_TEST_REQUIRE_PRIVATE_X11").as_deref() == Ok("1") {
            assert!(display.is_some(), "nested Niri did not open an X11 display");
        }
        display.map_or_else(Vec::new, |display| Self::for_display(&display))
    }

    fn for_display(display: &str) -> Vec<Self> {
        let display = display.strip_prefix(':').unwrap().parse::<u32>().unwrap();
        [
            PathBuf::from(format!("/tmp/.X11-unix/X{display}")),
            PathBuf::from(format!("/tmp/.X{display}-lock")),
        ]
        .into_iter()
        .map(Self::at)
        .collect()
    }

    pub fn at(path: PathBuf) -> Self {
        Self {
            identity: Self::identity(&path).expect("an X11 file of a running server"),
            path,
        }
    }

    fn identity(path: &Path) -> Option<(u64, u64, i64, i64)> {
        match fs::symlink_metadata(path) {
            Ok(info) => Some((info.dev(), info.ino(), info.ctime(), info.ctime_nsec())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => panic!("check {}: {error}", path.display()),
        }
    }

    pub fn remains(&self) -> bool {
        // Another desktop can acquire the display as soon as it is free.
        Self::identity(&self.path) == Some(self.identity)
    }
}
