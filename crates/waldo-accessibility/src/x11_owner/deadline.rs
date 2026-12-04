use std::{
    io,
    os::fd::AsFd,
    path::Path,
    time::{Duration, Instant},
};

use nix::{
    errno::Errno,
    poll::{PollFd, PollFlags, poll},
};
use waldo_endpoints::connect_local_socket;
use x11rb::{
    errors::ConnectError,
    reexports::x11rb_protocol::{
        parse_display::{ConnectAddress, parse_display},
        xauth::get_auth,
    },
    rust_connection::{DefaultStream, PollMode, RustConnection, Stream},
    utils::RawFdContainer,
};

pub(super) fn connect(
    display: &str,
    timeout: Duration,
) -> Result<(RustConnection<DeadlineStream>, usize), ConnectError> {
    let deadline = Instant::now() + timeout;
    let display = parse_display(Some(display))?;
    let path = display
        .connect_instruction()
        .find_map(|address| match address {
            ConnectAddress::Socket(path) => Some(path),
            _ => None,
        })
        .ok_or_else(|| io::Error::new(io::ErrorKind::AddrNotAvailable, "no local X11 socket"))?;
    let socket = connect_local_socket(Path::new(&path))?;
    let (stream, (family, address)) = DefaultStream::from_unix_stream(socket)?;
    // Use the same Xauthority lookup as RustConnection::connect.
    let (auth_name, auth_data) = get_auth(family, &address, display.display)
        .unwrap_or_default()
        .unwrap_or_default();
    let screen = usize::from(display.screen);
    let stream = DeadlineStream { stream, deadline };
    let connection =
        RustConnection::connect_to_stream_with_auth_info(stream, screen, auth_name, auth_data)?;
    Ok((connection, screen))
}

/// One deadline for setup and the whole ownership lookup. x11rb's
/// non-blocking stream still handles ancillary data and request buffering.
pub(super) struct DeadlineStream {
    stream: DefaultStream,
    deadline: Instant,
}

impl DeadlineStream {
    fn remaining(&self) -> io::Result<Duration> {
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "X11 ownership reply deadline elapsed",
            ));
        }
        Ok(remaining)
    }
}

impl Stream for DeadlineStream {
    fn poll(&self, mode: PollMode) -> io::Result<()> {
        let flags = match mode {
            PollMode::Readable => PollFlags::POLLIN,
            PollMode::Writable => PollFlags::POLLOUT,
            PollMode::ReadAndWritable => PollFlags::POLLIN | PollFlags::POLLOUT,
        };
        let mut descriptors = [PollFd::new(self.stream.as_fd(), flags)];
        loop {
            let timeout = self.remaining()?.as_millis().clamp(1, u128::from(u16::MAX)) as u16;
            match poll(&mut descriptors, timeout) {
                Ok(0) | Err(Errno::EINTR) => continue,
                Ok(_) => return Ok(()),
                Err(error) => return Err(error.into()),
            }
        }
    }

    fn read(&self, buf: &mut [u8], fds: &mut Vec<RawFdContainer>) -> io::Result<usize> {
        self.remaining()?;
        self.stream.read(buf, fds)
    }

    fn write(&self, buf: &[u8], fds: &mut Vec<RawFdContainer>) -> io::Result<usize> {
        self.remaining()?;
        self.stream.write(buf, fds)
    }

    fn write_vectored(
        &self,
        bufs: &[io::IoSlice<'_>],
        fds: &mut Vec<RawFdContainer>,
    ) -> io::Result<usize> {
        self.remaining()?;
        self.stream.write_vectored(bufs, fds)
    }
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
        let result = RustConnection::connect_to_stream(DeadlineStream { stream, deadline }, 0);

        assert!(
            matches!(result, Err(ConnectError::IoError(error)) if error.kind() == io::ErrorKind::TimedOut)
        );
    }
}
