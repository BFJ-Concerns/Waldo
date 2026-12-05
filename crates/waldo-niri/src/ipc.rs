//! Newline-delimited requests and replies on Niri's local IPC socket.

use std::{
    io::{self, BufRead, BufReader, Write},
    os::unix::net::UnixStream,
    time::{Duration, Instant},
};

use niri_ipc::{Reply, Request};

const MAX_REPLY_BYTES: usize = 1024 * 1024;

pub(crate) fn encode_request(request: &Request) -> io::Result<Vec<u8>> {
    let mut message = serde_json::to_vec(request).map_err(io::Error::from)?;
    message.push(b'\n');
    Ok(message)
}

pub(crate) fn write_request(
    stream: &mut UnixStream,
    mut pending: &[u8],
    deadline: Instant,
) -> io::Result<()> {
    while !pending.is_empty() {
        stream.set_write_timeout(Some(remaining(deadline)?))?;
        match stream.write(pending) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(count) => pending = &pending[count..],
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(reply_io(error)),
        }
    }
    Ok(())
}

pub(crate) fn read_reply(
    stream: &mut BufReader<UnixStream>,
    deadline: Instant,
) -> io::Result<Reply> {
    let mut reply = Vec::new();
    loop {
        stream
            .get_ref()
            .set_read_timeout(Some(remaining(deadline)?))?;
        let bytes = match stream.fill_buf() {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => result.map_err(reply_io)?,
        };
        if bytes.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "Niri IPC closed before the reply's newline",
            ));
        }
        let newline = bytes.iter().position(|byte| *byte == b'\n');
        let length = newline.map_or(bytes.len(), |end| end + 1);
        if reply.len() + length > MAX_REPLY_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Niri IPC reply exceeds 1 MiB",
            ));
        }
        reply.extend_from_slice(&bytes[..length]);
        stream.consume(length);
        if newline.is_some() {
            return serde_json::from_slice(&reply)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error));
        }
    }
}

fn remaining(deadline: Instant) -> io::Result<Duration> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(reply_io(io::ErrorKind::TimedOut.into()));
    }
    Ok(remaining)
}

fn reply_io(error: io::Error) -> io::Error {
    match error.kind() {
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => {
            io::Error::new(io::ErrorKind::TimedOut, "Niri IPC deadline elapsed")
        }
        _ => error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use niri_ipc::Response;

    #[test]
    fn a_write_after_its_deadline_sends_nothing() {
        let (mut client, server) = UnixStream::pair().unwrap();
        let error = write_request(&mut client, b"{}\n", Instant::now()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        server.set_nonblocking(true).unwrap();
        let mut byte = [0; 1];
        assert_eq!(
            io::Read::read(&mut &server, &mut byte).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn one_deadline_bounds_a_write_to_a_peer_that_reads_slowly() {
        let (mut client, server) = UnixStream::pair().unwrap();
        // The peer reads a little now and then, so each write makes some
        // progress: a deadline started afresh at each write would never
        // elapse, and the write would last until the peer gives up.
        let (finished, stop_reading) = std::sync::mpsc::channel::<()>();
        let peer = std::thread::spawn(move || {
            let started = Instant::now();
            let mut chunk = [0; 4096];
            server
                .set_read_timeout(Some(Duration::from_millis(100)))
                .unwrap();
            while started.elapsed() < Duration::from_secs(3)
                && matches!(
                    stop_reading.try_recv(),
                    Err(std::sync::mpsc::TryRecvError::Empty)
                )
            {
                std::thread::sleep(Duration::from_millis(50));
                if matches!(io::Read::read(&mut &server, &mut chunk), Ok(0)) {
                    break;
                }
            }
        });
        let request = vec![b' '; 16 * 1024 * 1024];
        let started = Instant::now();
        let error =
            write_request(&mut client, &request, started + Duration::from_millis(400)).unwrap_err();
        let took = started.elapsed();
        drop(finished);
        peer.join().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut, "{error:?}");
        assert!(
            took >= Duration::from_millis(400) && took < Duration::from_millis(1500),
            "{took:?}"
        );
    }

    #[test]
    fn each_read_consumes_only_one_newline_delimited_reply() {
        let (client, mut server) = UnixStream::pair().unwrap();
        server
            .write_all(b"{\"Ok\":\"Handled\"}\n{\"Err\":\"refused\"}\n")
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        // Split each frame across several buffered reads.
        let mut client = BufReader::with_capacity(10, client);
        assert!(matches!(
            read_reply(&mut client, deadline),
            Ok(Ok(Response::Handled))
        ));
        assert!(
            matches!(read_reply(&mut client, deadline), Ok(Err(message)) if message == "refused")
        );
    }

    #[test]
    fn eof_does_not_terminate_a_reply() {
        let (client, mut server) = UnixStream::pair().unwrap();
        server.write_all(b"{\"Ok\":\"Handled\"}").unwrap();
        drop(server);
        let deadline = Instant::now() + Duration::from_secs(1);
        let error = read_reply(&mut BufReader::new(client), deadline).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn reply_size_limit_applies_to_the_frame_including_its_newline() {
        for (length, accepted) in [(MAX_REPLY_BYTES, true), (MAX_REPLY_BYTES + 1, false)] {
            let (client, mut server) = UnixStream::pair().unwrap();
            let peer = std::thread::spawn(move || {
                let mut reply = b"{\"Ok\":\"Handled\"}".to_vec();
                reply.resize(length - 1, b' ');
                reply.push(b'\n');
                server.write_all(&reply).unwrap();
            });
            let deadline = Instant::now() + Duration::from_secs(2);
            let result = read_reply(&mut BufReader::new(client), deadline);
            peer.join().unwrap();
            if accepted {
                assert!(matches!(result, Ok(Ok(Response::Handled))));
            } else {
                let error = result.unwrap_err();
                assert_eq!(error.kind(), io::ErrorKind::InvalidData);
                assert!(error.to_string().contains("exceeds 1 MiB"));
            }
        }
    }
}
