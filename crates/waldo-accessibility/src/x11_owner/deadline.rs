use std::{
    io,
    path::Path,
    time::{Duration, Instant},
};

use waldo_endpoints::{X11DeadlineStream, connect_local_socket};
use x11rb::{
    errors::ConnectError,
    reexports::x11rb_protocol::{
        parse_display::{ConnectAddress, parse_display},
        xauth::get_auth,
    },
    rust_connection::{DefaultStream, RustConnection},
};

pub(super) fn connect(
    display: &str,
    timeout: Duration,
) -> Result<(RustConnection<X11DeadlineStream>, usize), ConnectError> {
    let deadline = Instant::now() + timeout;
    let display = parse_display(Some(display))?;
    let path = display
        .connect_instruction()
        .find_map(|address| match address {
            ConnectAddress::Socket(path) => Some(path),
            _ => None,
        })
        .ok_or_else(|| io::Error::new(io::ErrorKind::AddrNotAvailable, "no local X11 socket"))?;
    let socket = connect_local_socket(Path::new(&path), deadline)?;
    let (stream, (family, address)) = DefaultStream::from_unix_stream(socket)?;
    // Use the same Xauthority lookup as RustConnection::connect.
    let (auth_name, auth_data) = get_auth(family, &address, display.display)
        .unwrap_or_default()
        .unwrap_or_default();
    let screen = usize::from(display.screen);
    let stream = X11DeadlineStream::new(stream, deadline);
    let connection =
        RustConnection::connect_to_stream_with_auth_info(stream, screen, auth_name, auth_data)?;
    Ok((connection, screen))
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixStream;

    use super::*;

    #[test]
    fn a_server_that_never_answers_setup_expires_the_deadline() {
        let (client, _server) = UnixStream::pair().unwrap();
        let (stream, _) = DefaultStream::from_unix_stream(client).unwrap();
        let deadline = Instant::now() + Duration::from_millis(30);
        let result = RustConnection::connect_to_stream(X11DeadlineStream::new(stream, deadline), 0);

        assert!(
            matches!(result, Err(ConnectError::IoError(error)) if error.kind() == io::ErrorKind::TimedOut)
        );
    }
}
