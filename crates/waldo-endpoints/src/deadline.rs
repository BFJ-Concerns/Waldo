//! Waiting on a descriptor until a deadline, for the backends to share, so
//! that each counts its remaining time and retries an empty or interrupted
//! poll alike.

use std::{
    io,
    os::fd::BorrowedFd,
    time::{Duration, Instant},
};

use nix::{
    errno::Errno,
    poll::{PollFd, PollFlags, poll},
};

/// The time left until `deadline`. Once none is, the error is `TimedOut`
/// and says `elapsed`.
pub fn time_left(deadline: Instant, elapsed: &'static str) -> io::Result<Duration> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(io::Error::new(io::ErrorKind::TimedOut, elapsed));
    }
    Ok(remaining)
}

/// Waits until `descriptor` has one of `events`, has hung up or has failed;
/// the read or write that follows tells which. Fails as [`time_left`] does
/// once `deadline` has passed, even where the descriptor is ready.
pub fn wait_ready(
    descriptor: BorrowedFd<'_>,
    events: PollFlags,
    deadline: Instant,
    elapsed: &'static str,
) -> io::Result<()> {
    ready_events(descriptor, events, deadline, elapsed).map(|_| ())
}

/// Waits as [`wait_ready`] does, and gives what `descriptor` was ready with,
/// for a caller that treats one that has hung up apart.
pub fn ready_events(
    descriptor: BorrowedFd<'_>,
    events: PollFlags,
    deadline: Instant,
    elapsed: &'static str,
) -> io::Result<PollFlags> {
    let mut descriptors = [PollFd::new(descriptor, events)];
    loop {
        // At least a millisecond, so that the last fraction of one is waited
        // out in the kernel and not in this loop.
        let timeout = time_left(deadline, elapsed)?
            .as_millis()
            .clamp(1, u128::from(u16::MAX)) as u16;
        match poll(&mut descriptors, timeout) {
            Ok(0) | Err(Errno::EINTR) => continue,
            Ok(_) => return Ok(descriptors[0].revents().unwrap_or_else(PollFlags::empty)),
            Err(error) => return Err(error.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{io::Write, os::fd::AsFd, os::unix::net::UnixStream};

    use super::*;

    #[test]
    fn a_wait_ends_when_the_descriptor_is_ready_or_at_its_deadline() {
        let (reader, mut writer) = UnixStream::pair().unwrap();
        let wait =
            |deadline| wait_ready(reader.as_fd(), PollFlags::POLLIN, deadline, "nothing came");

        let started = Instant::now();
        let quiet = wait(started + Duration::from_millis(30)).unwrap_err();
        assert!(started.elapsed() >= Duration::from_millis(30));
        assert_eq!(quiet.kind(), io::ErrorKind::TimedOut);
        assert_eq!(quiet.to_string(), "nothing came");

        writer.write_all(b"x").unwrap();
        wait(Instant::now() + Duration::from_secs(30)).unwrap();
        let late = wait(started).unwrap_err();
        assert_eq!(late.kind(), io::ErrorKind::TimedOut);
    }

    #[test]
    fn a_wait_tells_a_descriptor_that_hung_up_from_one_with_something_to_read() {
        let (reader, mut writer) = UnixStream::pair().unwrap();
        let events = || {
            let deadline = Instant::now() + Duration::from_secs(30);
            ready_events(reader.as_fd(), PollFlags::POLLIN, deadline, "nothing came").unwrap()
        };

        writer.write_all(b"x").unwrap();
        assert_eq!(events(), PollFlags::POLLIN);
        drop(writer);
        assert!(events().contains(PollFlags::POLLHUP));
    }
}
