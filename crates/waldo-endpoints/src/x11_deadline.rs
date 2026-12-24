use std::{io, os::fd::AsFd, time::Instant};

use nix::poll::PollFlags;
use x11rb::{
    rust_connection::{DefaultStream, PollMode, Stream},
    utils::RawFdContainer,
};

use crate::deadline::{time_left, wait_ready};

const ELAPSED: &str = "X11 reply deadline elapsed";

/// One deadline for X11 setup and its requests. x11rb's
/// non-blocking stream still handles ancillary data and request buffering.
pub struct X11DeadlineStream {
    stream: DefaultStream,
    deadline: Instant,
}

impl X11DeadlineStream {
    /// Wrap a non-blocking X11 stream for one exchange.
    pub fn new(stream: DefaultStream, deadline: Instant) -> Self {
        Self { stream, deadline }
    }
}

impl Stream for X11DeadlineStream {
    fn poll(&self, mode: PollMode) -> io::Result<()> {
        let flags = match mode {
            PollMode::Readable => PollFlags::POLLIN,
            PollMode::Writable => PollFlags::POLLOUT,
            PollMode::ReadAndWritable => PollFlags::POLLIN | PollFlags::POLLOUT,
        };
        wait_ready(self.stream.as_fd(), flags, self.deadline, ELAPSED)
    }

    fn read(&self, buf: &mut [u8], fds: &mut Vec<RawFdContainer>) -> io::Result<usize> {
        time_left(self.deadline, ELAPSED)?;
        self.stream.read(buf, fds)
    }

    fn write(&self, buf: &[u8], fds: &mut Vec<RawFdContainer>) -> io::Result<usize> {
        time_left(self.deadline, ELAPSED)?;
        self.stream.write(buf, fds)
    }

    fn write_vectored(
        &self,
        bufs: &[io::IoSlice<'_>],
        fds: &mut Vec<RawFdContainer>,
    ) -> io::Result<usize> {
        time_left(self.deadline, ELAPSED)?;
        self.stream.write_vectored(bufs, fds)
    }
}
