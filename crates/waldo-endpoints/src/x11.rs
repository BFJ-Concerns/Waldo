use std::{
    fs,
    io::{self, Read},
    os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt},
    path::Path,
    time::Instant,
};

use nix::{
    libc,
    sys::socket::{getsockopt, sockopt::PeerCredentials},
};

use crate::{DesktopEndpoints, LOCAL_CONNECT_TIMEOUT, connect_local_socket};

impl DesktopEndpoints {
    /// Finds the XWayland listener Niri opened for this desktop. This does
    /// not connect to X11, which would activate Niri's on-demand satellite.
    pub fn niri_x11_display(&self) -> io::Result<Option<String>> {
        let path = self.niri_socket().map_err(io::Error::other)?;
        let ipc = connect_local_socket(path, Instant::now() + LOCAL_CONNECT_TIMEOUT)?;
        let peer = getsockopt(&ipc, PeerCredentials)?;
        Ok(display_owned_by(Path::new("/tmp"), peer.pid(), peer.uid()))
    }
}

fn display_owned_by(socket_root: &Path, pid: libc::pid_t, uid: libc::uid_t) -> Option<String> {
    // Niri writes its own PID to the X server lock when it binds the
    // corresponding socket, before any XWayland process is started.
    let sockets = fs::read_dir(socket_root.join(".X11-unix")).ok()?;
    sockets.filter_map(Result::ok).find_map(|entry| {
        let name = entry.file_name();
        let display = name.to_str()?.strip_prefix('X')?;
        let socket = entry.metadata().ok()?;
        if display.is_empty()
            || !display.bytes().all(|byte| byte.is_ascii_digit())
            || !socket.file_type().is_socket()
            || socket.uid() != uid
        {
            return None;
        }

        let lock = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(socket_root.join(format!(".X{display}-lock")))
            .ok()?;
        let metadata = lock.metadata().ok()?;
        if !metadata.is_file() || metadata.uid() != uid {
            return None;
        }
        let mut owner = String::new();
        lock.take(32).read_to_string(&mut owner).ok()?;
        (owner.trim().parse() == Ok(pid)).then(|| format!(":{display}"))
    })
}

#[cfg(test)]
mod tests {
    use std::{env, fs, os::unix::net::UnixListener};

    use nix::unistd::{geteuid, mkdtemp};

    use super::display_owned_by;

    #[test]
    fn only_the_socket_matching_the_compositor_is_selected() {
        let root = mkdtemp(&env::temp_dir().join("waldo-x11-XXXXXX")).unwrap();
        let sockets = root.join(".X11-unix");
        fs::create_dir(&sockets).unwrap();
        fs::write(root.join(".X1-lock"), "        11\n").unwrap();
        fs::write(root.join(".X2-lock"), "        22\n").unwrap();
        fs::write(root.join(".X3-lock"), "        22\n").unwrap();
        let _other_desktop = UnixListener::bind(sockets.join("X1")).unwrap();
        let uid = geteuid().as_raw();
        let stale_lock = display_owned_by(&root, 22, uid);
        let _selected_desktop = UnixListener::bind(sockets.join("X3")).unwrap();
        let selected_display = display_owned_by(&root, 22, uid);
        let wrong_user = display_owned_by(&root, 22, uid ^ 1);
        fs::remove_dir_all(&root).unwrap();

        assert_eq!(stale_lock, None);
        assert_eq!(wrong_user, None);
        assert_eq!(selected_display.as_deref(), Some(":3"));
    }
}
