use std::{
    fs::File,
    io::{self, Read, Write},
    path::Path,
    time::Instant,
};

use waldo_endpoints::{X11DeadlineStream, connect_local_socket};
use x11rb::{
    connection::Connection,
    protocol::xproto::{ConfigureWindowAux, ConnectionExt, MapState, WindowClass},
    rust_connection::{DefaultStream, RustConnection},
};

use crate::DesktopSpec;

const X_AUTH_PROTOCOL: &[u8] = b"MIT-MAGIC-COOKIE-1";

pub(super) fn write_authority(path: &Path) -> io::Result<[u8; 16]> {
    let mut cookie = [0; 16];
    File::open("/dev/urandom")?.read_exact(&mut cookie)?;
    let mut file = File::create(path)?;
    // FamilyWild matches the display number Xvfb chooses via -displayfd
    // and the local transport Niri uses. The cookie is unique to this Xvfb.
    file.write_all(&u16::MAX.to_be_bytes())?;
    for field in [b"".as_slice(), b"", X_AUTH_PROTOCOL, &cookie] {
        file.write_all(&(field.len() as u16).to_be_bytes())?;
        file.write_all(field)?;
    }
    Ok(cookie)
}

pub(super) fn resize_compositor_window(
    display: u32,
    cookie: [u8; 16],
    spec: &DesktopSpec,
    deadline: Instant,
) -> Result<(), Box<dyn std::error::Error>> {
    let path = format!("/tmp/.X11-unix/X{display}");
    resize_on_socket(Path::new(&path), cookie, spec, deadline)
}

fn resize_on_socket(
    path: &Path,
    cookie: [u8; 16],
    spec: &DesktopSpec,
    deadline: Instant,
) -> Result<(), Box<dyn std::error::Error>> {
    let stream = connect_local_socket(path, deadline)?;
    let (stream, _) = DefaultStream::from_unix_stream(stream)?;
    let connection = RustConnection::connect_to_stream_with_auth_info(
        X11DeadlineStream::new(stream, deadline),
        0,
        X_AUTH_PROTOCOL.to_vec(),
        cookie.to_vec(),
    )?;
    let root = connection.setup().roots[0].root;
    // Xvfb's screen size is independent of the windowed compositor's
    // initial window size. The compositor owns the only visible X window
    // on this display, whose dimensions determine its Wayland output.
    let windows = connection.query_tree(root)?.reply()?.children;
    for window in windows {
        let attributes = connection.get_window_attributes(window)?.reply()?;
        if attributes.class == WindowClass::INPUT_OUTPUT
            && attributes.map_state == MapState::VIEWABLE
        {
            connection
                .configure_window(
                    window,
                    &ConfigureWindowAux::new()
                        .width(spec.output_width)
                        .height(spec.output_height),
                )?
                .check()?;
            return Ok(());
        }
    }
    Err(io::Error::other("the compositor did not map an X window").into())
}

#[cfg(test)]
mod tests {
    use std::{
        io::{ErrorKind, Read},
        os::unix::net::UnixListener,
        sync::mpsc,
        thread,
        time::{Duration, Instant},
    };

    use x11rb::errors::ConnectError;

    use super::resize_on_socket;
    use crate::DesktopSpec;

    #[test]
    fn a_display_that_stalls_its_setup_reply_fails_at_the_deadline() {
        let directory =
            nix::unistd::mkdtemp(&std::env::temp_dir().join("waldo-x11-stall-XXXXXX")).unwrap();
        let path = directory.join("X0");
        let listener = UnixListener::bind(&path).unwrap();
        let (finished, hold_open) = mpsc::channel::<()>();
        let peer = thread::spawn(move || {
            // A client that gave up before it connected leaves nothing to
            // accept, so the peer stops waiting once the client returns.
            listener.set_nonblocking(true).unwrap();
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error) if error.kind() == ErrorKind::WouldBlock => {
                        if let Err(mpsc::RecvTimeoutError::Disconnected) =
                            hold_open.recv_timeout(Duration::from_millis(5))
                        {
                            return false;
                        }
                    }
                    Err(error) => panic!("accept the client: {error}"),
                }
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            // Read the setup header and keep the connection open without replying.
            let mut setup = [0; 12];
            let received_setup = stream.read_exact(&mut setup).is_ok();
            let _ = hold_open.recv_timeout(Duration::from_secs(5));
            received_setup
        });
        let started = Instant::now();
        let result = resize_on_socket(
            &path,
            [0; 16],
            &DesktopSpec::in_directory(&directory),
            started + Duration::from_secs(1),
        );
        let took = started.elapsed();
        drop(finished);
        let received_setup = peer.join().unwrap();
        std::fs::remove_dir_all(directory).unwrap();

        assert!(
            received_setup,
            "the peer never received an X11 setup request"
        );
        let error = result.unwrap_err();
        assert!(
            matches!(
                error.downcast_ref::<ConnectError>(),
                Some(ConnectError::IoError(error)) if error.kind() == ErrorKind::TimedOut
            ),
            "expected an X11 handshake timeout, got {error:?}"
        );
        assert!(took < Duration::from_secs(3), "took {took:?}");
    }
}
