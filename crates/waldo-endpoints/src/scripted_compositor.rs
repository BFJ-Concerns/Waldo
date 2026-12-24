//! A compositor a test scripts by hand on the other end of a socket pair,
//! so that it can answer one stage of a client's set-up and leave the next
//! unanswered, late or out of order.
//!
//! It speaks only the Wayland wire format: it reads requests whole and
//! writes events the test names by object and opcode. It can send a file
//! descriptor with an event, and drops those that come with a request.

use std::{
    io::{self, IoSlice, Read, Write},
    os::{
        fd::{AsRawFd, BorrowedFd},
        unix::net::UnixStream,
    },
    time::Duration,
};

use nix::sys::socket::{ControlMessage, MsgFlags, sendmsg};
use wayland_client::Connection;

/// One request the client sent.
#[derive(Debug)]
pub struct Request {
    pub object: u32,
    pub opcode: u16,
    pub body: Vec<u8>,
}

impl Request {
    /// The argument word at `index`, counting from zero.
    pub fn word(&self, index: usize) -> u32 {
        u32::from_ne_bytes(self.body[index * 4..index * 4 + 4].try_into().unwrap())
    }

    /// A `wl_registry.bind`'s global name, interface and new object.
    pub fn binding(&self) -> Option<(u32, String, u32)> {
        if self.opcode != 0 || self.body.len() < 12 {
            return None;
        }
        let name = self.word(0);
        let length = self.word(1) as usize;
        let interface = self.body.get(8..8 + length.checked_sub(1)?)?;
        let rest = 8 + length.next_multiple_of(4);
        let object = u32::from_ne_bytes(self.body.get(rest + 4..rest + 8)?.try_into().ok()?);
        Some((name, String::from_utf8(interface.to_vec()).ok()?, object))
    }
}

/// The compositor's end of a client connection.
pub struct ScriptedCompositor {
    socket: UnixStream,
}

/// What the client sent up to and including a `wl_display.sync`.
#[derive(Debug)]
pub struct Sync {
    /// The callback the compositor answers to finish the round trip.
    pub callback: u32,
    /// The requests sent before the sync, in order.
    pub before: Vec<Request>,
}

impl Sync {
    /// The object a `wl_display.get_registry` before the sync created.
    pub fn registry(&self) -> Option<u32> {
        self.before
            .iter()
            .find(|request| request.object == 1 && request.opcode == 1)
            .map(|request| request.word(0))
    }

    /// The new object of the first binding of `interface` before the sync.
    pub fn bound(&self, interface: &str) -> Option<u32> {
        self.before.iter().find_map(|request| {
            request
                .binding()
                .filter(|(_, bound, _)| bound == interface)
                .map(|(_, _, object)| object)
        })
    }

    /// The new objects every binding of `interface` before the sync made.
    pub fn all_bound(&self, interface: &str) -> Vec<u32> {
        self.before
            .iter()
            .filter_map(Request::binding)
            .filter(|(_, bound, _)| bound == interface)
            .map(|(_, _, object)| object)
            .collect()
    }
}

impl ScriptedCompositor {
    /// A client connection and the compositor at its other end. Reads
    /// give up after `patience`, so that a client that sends nothing fails
    /// the test rather than holding it.
    pub fn pair(patience: Duration) -> io::Result<(Connection, Self)> {
        let (client, socket) = UnixStream::pair()?;
        let connection = Connection::from_socket(client).map_err(io::Error::other)?;
        Ok((connection, Self::on(socket, patience)?))
    }

    /// The compositor's end of a client connection a test accepted.
    pub fn on(socket: UnixStream, patience: Duration) -> io::Result<Self> {
        socket.set_read_timeout(Some(patience))?;
        Ok(Self { socket })
    }

    /// Another handle on the compositor's end, so that a test can send an
    /// event while its peer thread waits for the client's next request.
    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(Self {
            socket: self.socket.try_clone()?,
        })
    }

    /// Reads the next whole request.
    pub fn read_request(&mut self) -> io::Result<Request> {
        let mut header = [0; 8];
        self.socket.read_exact(&mut header)?;
        let object = u32::from_ne_bytes(header[..4].try_into().unwrap());
        let kind = u32::from_ne_bytes(header[4..].try_into().unwrap());
        let size = (kind >> 16) as usize;
        if size < 8 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "a request shorter than its header",
            ));
        }
        let mut body = vec![0; size - 8];
        self.socket.read_exact(&mut body)?;
        Ok(Request {
            object,
            opcode: kind as u16,
            body,
        })
    }

    /// Reads requests up to the next `wl_display.sync`.
    pub fn read_until_sync(&mut self) -> io::Result<Sync> {
        let mut before = Vec::new();
        loop {
            let request = self.read_request()?;
            if request.object == 1 && request.opcode == 0 {
                return Ok(Sync {
                    callback: request.word(0),
                    before,
                });
            }
            before.push(request);
        }
    }

    /// Sends one event of `words`, already in wire order.
    pub fn event(&mut self, object: u32, opcode: u16, words: &[u8]) -> io::Result<()> {
        self.events_together(&[(object, opcode, words)])
    }

    /// Sends several events, each an object, opcode and `words`, in one
    /// write, so that the client reads them in one dispatch.
    pub fn events_together(&mut self, events: &[(u32, u16, &[u8])]) -> io::Result<()> {
        let mut message = Vec::new();
        for (object, opcode, words) in events {
            push_event(&mut message, *object, *opcode, words)?;
        }
        self.socket.write_all(&message)
    }

    /// Sends one event with a file descriptor. `words` leaves the
    /// descriptor out, as the wire format does.
    pub fn event_with_descriptor(
        &mut self,
        object: u32,
        opcode: u16,
        words: &[u8],
        descriptor: BorrowedFd<'_>,
    ) -> io::Result<()> {
        let mut message = Vec::new();
        push_event(&mut message, object, opcode, words)?;
        let sent = sendmsg::<()>(
            self.socket.as_raw_fd(),
            &[IoSlice::new(&message)],
            &[ControlMessage::ScmRights(&[descriptor.as_raw_fd()])],
            MsgFlags::empty(),
            None,
        )?;
        // The descriptor went with the first byte.
        self.socket.write_all(&message[sent..])
    }

    /// Advertises a global on `registry`.
    pub fn global(
        &mut self,
        registry: u32,
        name: u32,
        interface: &str,
        version: u32,
    ) -> io::Result<()> {
        let mut words = name.to_ne_bytes().to_vec();
        push_string(&mut words, interface);
        words.extend_from_slice(&version.to_ne_bytes());
        self.event(registry, 0, &words)
    }

    /// Finishes a round trip by answering its callback.
    pub fn done(&mut self, sync: &Sync) -> io::Result<()> {
        self.event(sync.callback, 0, &0u32.to_ne_bytes())
    }
}

fn push_event(message: &mut Vec<u8>, object: u32, opcode: u16, words: &[u8]) -> io::Result<()> {
    let size = u32::try_from(8 + words.len()).map_err(io::Error::other)?;
    message.extend_from_slice(&object.to_ne_bytes());
    message.extend_from_slice(&((size << 16) | u32::from(opcode)).to_ne_bytes());
    message.extend_from_slice(words);
    Ok(())
}

/// Appends a Wayland string argument: its length with the terminator, the
/// bytes, the terminator and padding to a whole word.
pub fn push_string(words: &mut Vec<u8>, text: &str) {
    words.extend_from_slice(&u32::try_from(text.len() + 1).unwrap().to_ne_bytes());
    words.extend_from_slice(text.as_bytes());
    words.push(0);
    words.resize(words.len().next_multiple_of(4), 0);
}
