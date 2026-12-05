use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use waldo_endpoints::{
    DesktopEndpoints,
    wayland_wait::{dispatch_until, read_registry},
};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, WEnum,
    protocol::{wl_buffer, wl_callback, wl_output, wl_shm, wl_shm_pool},
};

use wayland_protocols_wlr::screencopy::v1::client::{
    zwlr_screencopy_frame_v1::{self, ZwlrScreencopyFrameV1},
    zwlr_screencopy_manager_v1::{self, ZwlrScreencopyManagerV1},
};

use crate::{
    CaptureError, encode,
    shm::{self, ShmBuffer},
};

const CAPTURE_TIMEOUT: Duration = Duration::from_secs(10);

/// One completed in-memory capture, oriented to the output's logical desktop.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Capture {
    pub png: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub captured_at_unix_ms: u64,
}

/// Captures the outputs of a named desktop.
#[derive(Clone, Debug)]
pub struct Screencopy {
    endpoints: DesktopEndpoints,
}

impl Screencopy {
    pub fn new(endpoints: DesktopEndpoints) -> Self {
        Self { endpoints }
    }

    pub fn capture_output(&self, output_name: &str) -> Result<Capture, CaptureError> {
        self.capture(output_name, None, true)
    }

    pub fn capture_output_without_cursor(
        &self,
        output_name: &str,
    ) -> Result<Capture, CaptureError> {
        self.capture(output_name, None, false)
    }

    pub fn capture_region(
        &self,
        output_name: &str,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    ) -> Result<Capture, CaptureError> {
        self.capture(output_name, Some((x, y, width, height)), true)
    }

    pub fn capture_region_without_cursor(
        &self,
        output_name: &str,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    ) -> Result<Capture, CaptureError> {
        self.capture(output_name, Some((x, y, width, height)), false)
    }

    fn capture(
        &self,
        output_name: &str,
        region: Option<(i32, i32, i32, i32)>,
        overlay_cursor: bool,
    ) -> Result<Capture, CaptureError> {
        let deadline = Instant::now() + CAPTURE_TIMEOUT;
        let connection = self
            .endpoints
            .connect_wayland_until(deadline)
            .map_err(|error| CaptureError::Wayland(error.to_string()))?;
        Self::capture_on(&connection, output_name, region, overlay_cursor, deadline)
    }

    fn capture_on(
        connection: &Connection,
        output_name: &str,
        region: Option<(i32, i32, i32, i32)>,
        overlay_cursor: bool,
        deadline: Instant,
    ) -> Result<Capture, CaptureError> {
        let (registry, globals) =
            read_registry(connection, deadline).map_err(wayland_wait_error)?;
        let mut queue = connection.new_event_queue::<State>();
        let handle = queue.handle();
        let shm = globals
            .iter()
            .find(|global| global.interface == "wl_shm" && global.version >= 1)
            .ok_or(CaptureError::ProtocolMissing("wl_shm"))?;
        let shm = registry.bind::<wl_shm::WlShm, _, _>(shm.name, 1, &handle, ());
        let manager = globals
            .iter()
            .find(|global| global.interface == "zwlr_screencopy_manager_v1" && global.version >= 1)
            .ok_or(CaptureError::ProtocolMissing("zwlr_screencopy_manager_v1"))?;
        let manager = registry.bind::<ZwlrScreencopyManagerV1, _, _>(
            manager.name,
            manager.version.min(3),
            &handle,
            (),
        );
        let mut state = State::new(shm);

        for global in globals
            .iter()
            .filter(|global| global.interface == "wl_output")
        {
            // Version 4 is the first that reports the output names captures are requested by.
            if global.version < 4 {
                return Err(CaptureError::Wayland(format!(
                    "the compositor offers wl_output version {}; capture needs version 4 for output names",
                    global.version,
                )));
            }
            let output = registry.bind::<wl_output::WlOutput, _, _>(global.name, 4, &handle, ());
            state.outputs.push(OutputRecord {
                output,
                name: None,
                transform: None,
            });
        }
        connection.display().sync(&handle, ());
        dispatch_until(&mut queue, &mut state, deadline, |state| {
            state.outputs_synced
        })
        .map_err(wayland_wait_error)?;
        let output = state
            .outputs
            .iter()
            .find(|output| output.name.as_deref() == Some(output_name))
            .ok_or_else(|| CaptureError::OutputMissing(output_name.to_owned()))?;
        state.transform = output.transform.ok_or_else(|| {
            CaptureError::Wayland("output did not report a supported transform".into())
        })?;
        let output = output.output.clone();

        let frame = match region {
            Some((x, y, width, height)) => manager.capture_output_region(
                overlay_cursor as i32,
                &output,
                x,
                y,
                width,
                height,
                &handle,
                (),
            ),
            None => manager.capture_output(overlay_cursor as i32, &output, &handle, ()),
        };
        state.frame = Some(frame);
        dispatch_until(&mut queue, &mut state, deadline, |state| {
            state.result.is_some()
        })
        .map_err(wayland_wait_error)?;
        state
            .result
            .take()
            .expect("capture loop exits only with a result")
    }
}

fn wayland_wait_error(error: std::io::Error) -> CaptureError {
    if error.kind() == std::io::ErrorKind::TimedOut {
        CaptureError::TimedOut
    } else {
        CaptureError::Wayland(error.to_string())
    }
}

struct OutputRecord {
    output: wl_output::WlOutput,
    name: Option<String>,
    transform: Option<wl_output::Transform>,
}

struct BufferOffer {
    format: wl_shm::Format,
    width: u32,
    height: u32,
    stride: u32,
}

struct State {
    shm: wl_shm::WlShm,
    outputs: Vec<OutputRecord>,
    outputs_synced: bool,
    frame: Option<ZwlrScreencopyFrameV1>,
    offer: Option<BufferOffer>,
    buffer: Option<ShmBuffer>,
    y_inverted: bool,
    transform: wl_output::Transform,
    result: Option<Result<Capture, CaptureError>>,
}

impl State {
    fn new(shm: wl_shm::WlShm) -> Self {
        Self {
            shm,
            outputs: Vec::new(),
            outputs_synced: false,
            frame: None,
            offer: None,
            buffer: None,
            y_inverted: false,
            transform: wl_output::Transform::Normal,
            result: None,
        }
    }

    /// Records how the capture ended. The first ending stands: an event
    /// arriving after it, in the same dispatch, cannot replace the
    /// diagnostic that ended the capture.
    fn finish(&mut self, result: Result<Capture, CaptureError>) {
        self.result.get_or_insert(result);
    }

    fn begin_copy(&mut self, queue: &QueueHandle<Self>) {
        if self.result.is_some() {
            return;
        }
        let Some(offer) = self.offer.take() else {
            self.finish(Err(CaptureError::UnsupportedFormat(
                "compositor offered no wl_shm format".into(),
            )));
            return;
        };
        match shm::allocate(
            &self.shm,
            queue,
            offer.width,
            offer.height,
            offer.stride,
            offer.format,
        ) {
            Ok(buffer) => {
                if let Some(frame) = &self.frame {
                    frame.copy(&buffer.buffer);
                }
                self.buffer = Some(buffer);
            }
            Err(error) => self.finish(Err(error)),
        }
    }
}

/// Whether the frame's rows arrive bottom-up. The manager is bound at
/// version 3 at most, where y-invert is the only flag; a bit beyond it has
/// no meaning this capture knows, so the image's orientation cannot be
/// established and the capture is refused rather than guessed.
fn y_inverted(flags: WEnum<zwlr_screencopy_frame_v1::Flags>) -> Result<bool, CaptureError> {
    match flags {
        WEnum::Value(flags) => Ok(flags.contains(zwlr_screencopy_frame_v1::Flags::YInvert)),
        WEnum::Unknown(bits) => Err(CaptureError::Wayland(format!(
            "the compositor sent screencopy frame flags {bits:#x}, which include bits \
             whose effect on the image's orientation is unknown"
        ))),
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        _: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        state.outputs_synced = true;
    }
}

impl Dispatch<wl_output::WlOutput, ()> for State {
    fn event(
        state: &mut Self,
        proxy: &wl_output::WlOutput,
        event: wl_output::Event,
        _data: &(),
        _connection: &Connection,
        _queue: &QueueHandle<Self>,
    ) {
        if let Some(record) = state.outputs.iter_mut().find(|item| item.output == *proxy) {
            match event {
                wl_output::Event::Name { name } => record.name = Some(name),
                wl_output::Event::Geometry { transform, .. } => {
                    record.transform = match transform {
                        WEnum::Value(transform) => Some(transform),
                        WEnum::Unknown(_) => None,
                    };
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<wl_shm::WlShm, ()> for State {
    fn event(
        _state: &mut Self,
        _proxy: &wl_shm::WlShm,
        _event: wl_shm::Event,
        _data: &(),
        _connection: &Connection,
        _queue: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwlrScreencopyManagerV1, ()> for State {
    fn event(
        _state: &mut Self,
        _proxy: &ZwlrScreencopyManagerV1,
        _event: zwlr_screencopy_manager_v1::Event,
        _data: &(),
        _connection: &Connection,
        _queue: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwlrScreencopyFrameV1, ()> for State {
    fn event(
        state: &mut Self,
        proxy: &ZwlrScreencopyFrameV1,
        event: zwlr_screencopy_frame_v1::Event,
        _data: &(),
        _connection: &Connection,
        queue: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_screencopy_frame_v1::Event::Buffer {
                format,
                width,
                height,
                stride,
            } => match format {
                WEnum::Value(format @ (wl_shm::Format::Argb8888 | wl_shm::Format::Xrgb8888)) => {
                    state.offer = Some(BufferOffer {
                        format,
                        width,
                        height,
                        stride,
                    });
                    if proxy.version() < 3 {
                        state.begin_copy(queue);
                    }
                }
                WEnum::Value(other) => {
                    state.finish(Err(CaptureError::UnsupportedFormat(format!("{other:?}"))));
                }
                WEnum::Unknown(value) => {
                    state.finish(Err(CaptureError::UnsupportedFormat(value.to_string())));
                }
            },
            zwlr_screencopy_frame_v1::Event::BufferDone => state.begin_copy(queue),
            zwlr_screencopy_frame_v1::Event::Flags { flags } => match y_inverted(flags) {
                Ok(inverted) => state.y_inverted = inverted,
                Err(error) => state.finish(Err(error)),
            },
            zwlr_screencopy_frame_v1::Event::Damage { .. } => {
                // Damage is change metadata, not a crop. The compositor copies into
                // the complete offered buffer and Ready always encodes that full extent.
            }
            zwlr_screencopy_frame_v1::Event::Ready { .. } if state.result.is_some() => {
                // The capture has already ended; its frame is not encoded.
                proxy.destroy();
            }
            zwlr_screencopy_frame_v1::Event::Ready { .. } => {
                // Timestamp the completed frame before PNG encoding. Encoding can be
                // comparatively slow and must not make fresh evidence look newer than it is.
                let captured_at_unix_ms = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX));
                let result = match &state.buffer {
                    Some(buffer) => captured_at_unix_ms
                        .map_err(|error| CaptureError::Wayland(error.to_string()))
                        .and_then(|captured_at_unix_ms| {
                            encode::png(buffer, state.y_inverted, state.transform).map(
                                |(png, width, height)| Capture {
                                    png,
                                    width,
                                    height,
                                    captured_at_unix_ms,
                                },
                            )
                        }),
                    None => Err(CaptureError::InvalidBuffer(
                        "ready arrived before a copy buffer was created".into(),
                    )),
                };
                proxy.destroy();
                state.finish(result);
            }
            zwlr_screencopy_frame_v1::Event::Failed => {
                proxy.destroy();
                state.finish(Err(CaptureError::CompositorFailed));
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_shm_pool::WlShmPool, ()> for State {
    fn event(
        _state: &mut Self,
        _proxy: &wl_shm_pool::WlShmPool,
        _event: wl_shm_pool::Event,
        _data: &(),
        _connection: &Connection,
        _queue: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_buffer::WlBuffer, ()> for State {
    fn event(
        _state: &mut Self,
        _proxy: &wl_buffer::WlBuffer,
        _event: wl_buffer::Event,
        _data: &(),
        _connection: &Connection,
        _queue: &QueueHandle<Self>,
    ) {
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{self, Read, Write},
        os::unix::net::UnixStream,
        thread,
    };

    use waldo_endpoints::scripted_compositor::{ScriptedCompositor, push_string};
    use wayland_client::protocol::wl_registry::WlRegistry;

    use super::*;

    /// Sends a native-endian Wayland message on the test compositor's socket.
    fn send_event(socket: &mut UnixStream, id: u32, opcode: u16, words: &[u8]) -> io::Result<()> {
        let size = u32::try_from(8 + words.len()).unwrap();
        socket.write_all(&id.to_ne_bytes())?;
        socket.write_all(&((size << 16) | u32::from(opcode)).to_ne_bytes())?;
        socket.write_all(words)
    }

    fn announce_global(socket: &mut UnixStream, registry: u32, name: u32, interface: &str) {
        let mut words = name.to_ne_bytes().to_vec();
        words.extend_from_slice(&u32::try_from(interface.len() + 1).unwrap().to_ne_bytes());
        words.extend_from_slice(interface.as_bytes());
        words.push(0);
        words.resize(words.len().next_multiple_of(4), 0);
        words.extend_from_slice(&1u32.to_ne_bytes());
        send_event(socket, registry, 0, &words).unwrap();
    }

    const FRAME_BUFFER: u16 = 0;
    const FRAME_FLAGS: u16 = 1;
    const FRAME_READY: u16 = 2;
    const FRAME_BUFFER_DONE: u16 = 6;
    const FRAME_COPY: u16 = 0;
    const SHM_XRGB8888: u32 = 1;
    const SHM_ABGR8888: u32 = 0x3432_4241;

    fn words(args: &[u32]) -> Vec<u8> {
        args.iter().flat_map(|arg| arg.to_ne_bytes()).collect()
    }

    /// Runs a capture of output "test" against a compositor that offers
    /// version 3 screencopy and one named output, and hands the frame the
    /// capture requests to `frame`, which plays the rest of the protocol.
    fn capture_against(
        frame: impl FnOnce(&mut ScriptedCompositor, u32) + Send + 'static,
    ) -> Result<Capture, CaptureError> {
        let (connection, mut compositor) =
            ScriptedCompositor::pair(Duration::from_secs(5)).unwrap();
        let peer = thread::spawn(move || {
            let registry = compositor.read_until_sync().unwrap();
            let id = registry.registry().unwrap();
            compositor.global(id, 1, "wl_shm", 1).unwrap();
            compositor
                .global(id, 2, "zwlr_screencopy_manager_v1", 3)
                .unwrap();
            compositor.global(id, 3, "wl_output", 4).unwrap();
            compositor.done(&registry).unwrap();

            let outputs = compositor.read_until_sync().unwrap();
            let manager = outputs.bound("zwlr_screencopy_manager_v1").unwrap();
            let output = outputs.bound("wl_output").unwrap();
            let mut geometry = words(&[0, 0, 0, 0, 0]);
            push_string(&mut geometry, "make");
            push_string(&mut geometry, "model");
            geometry.extend_from_slice(&0i32.to_ne_bytes());
            compositor.event(output, 0, &geometry).unwrap();
            let mut name = Vec::new();
            push_string(&mut name, "test");
            compositor.event(output, 4, &name).unwrap();
            compositor.done(&outputs).unwrap();

            let capture = loop {
                let request = compositor.read_request().unwrap();
                if request.object == manager && request.opcode == 0 {
                    break request;
                }
            };
            frame(&mut compositor, capture.word(0));
            // The client may still be writing when the frame ends.
            compositor
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        let result = Screencopy::capture_on(&connection, "test", None, false, deadline);
        drop(peer.join().unwrap());
        result
    }

    #[test]
    fn an_unsupported_format_is_reported_when_buffer_done_follows_it() {
        let result = capture_against(|compositor, frame| {
            compositor
                .events_together(&[
                    (frame, FRAME_BUFFER, &words(&[SHM_ABGR8888, 2, 2, 8])),
                    (frame, FRAME_BUFFER_DONE, &[]),
                ])
                .unwrap();
        });

        match result {
            Err(CaptureError::UnsupportedFormat(format)) => {
                assert_eq!(format, "Abgr8888");
            }
            other => panic!("expected the offered format to be reported, got {other:?}"),
        }
    }

    #[test]
    fn unknown_frame_flags_refuse_the_capture() {
        let result = capture_against(|compositor, frame| {
            compositor
                .events_together(&[
                    (frame, FRAME_BUFFER, &words(&[SHM_XRGB8888, 2, 2, 8])),
                    (frame, FRAME_BUFFER_DONE, &[]),
                ])
                .unwrap();
            while !matches!(
                compositor.read_request().unwrap(),
                request if request.object == frame && request.opcode == FRAME_COPY
            ) {}
            // y-invert with a bit no bound version defines, then the frame.
            compositor
                .events_together(&[
                    (frame, FRAME_FLAGS, &words(&[3])),
                    (frame, FRAME_READY, &words(&[0, 0, 0])),
                ])
                .unwrap();
        });

        match result {
            Err(CaptureError::Wayland(message)) => {
                assert!(message.contains("0x3"), "{message}");
            }
            other => panic!("expected unknown flags to refuse the capture, got {other:?}"),
        }
    }

    // Drive the frame handler synchronously so back-to-back events cannot
    // be separated by the capture loop returning after the first.
    fn dispatch_frame(
        events: impl FnOnce(&mut State, &dyn Fn(&mut State, zwlr_screencopy_frame_v1::Event)),
    ) -> State {
        let (connection, _peer) = ScriptedCompositor::pair(Duration::from_secs(5)).unwrap();
        // The frame only needs client-side object IDs for these events.
        let registry_queue = connection.new_event_queue::<TestRegistry>();
        let registry = connection
            .display()
            .get_registry(&registry_queue.handle(), ());
        let queue = connection.new_event_queue::<State>();
        let handle = queue.handle();
        let shm = registry.bind::<wl_shm::WlShm, _, _>(1, 1, &handle, ());
        let manager = registry.bind::<ZwlrScreencopyManagerV1, _, _>(2, 3, &handle, ());
        let output = registry.bind::<wl_output::WlOutput, _, _>(3, 4, &handle, ());
        let frame = manager.capture_output(0, &output, &handle, ());
        let mut state = State::new(shm);
        state.frame = Some(frame.clone());
        events(&mut state, &|state, event| {
            State::event(state, &frame, event, &(), &connection, &handle);
        });
        state
    }

    struct TestRegistry;

    wayland_client::delegate_noop!(TestRegistry: ignore WlRegistry);

    #[test]
    fn buffer_done_cannot_replace_the_unsupported_format_error() {
        use zwlr_screencopy_frame_v1::Event;

        let state = dispatch_frame(|state, dispatch| {
            dispatch(
                state,
                Event::Buffer {
                    format: WEnum::Value(wl_shm::Format::Abgr8888),
                    width: 2,
                    height: 2,
                    stride: 8,
                },
            );
            dispatch(state, Event::BufferDone);
        });

        let error = state.result.unwrap().unwrap_err();
        assert!(
            matches!(&error, CaptureError::UnsupportedFormat(format) if format == "Abgr8888"),
            "{error:?}"
        );
    }

    #[test]
    fn known_frame_flags_set_the_orientation_of_the_encoded_rows() {
        use zwlr_screencopy_frame_v1::{Event, Flags};

        for (flags, expected_rows) in [
            (Flags::empty(), [[255, 0, 0], [0, 0, 255]]),
            (Flags::YInvert, [[0, 0, 255], [255, 0, 0]]),
        ] {
            let state = dispatch_frame(|state, dispatch| {
                dispatch(
                    state,
                    Event::Buffer {
                        format: WEnum::Value(wl_shm::Format::Xrgb8888),
                        width: 1,
                        height: 2,
                        stride: 4,
                    },
                );
                dispatch(state, Event::BufferDone);
                let pixels = &mut state.buffer.as_mut().unwrap().map;
                pixels[..4].copy_from_slice(&0x00ff_0000u32.to_ne_bytes());
                pixels[4..].copy_from_slice(&0x0000_00ffu32.to_ne_bytes());
                dispatch(
                    state,
                    Event::Flags {
                        flags: WEnum::Value(flags),
                    },
                );
                dispatch(
                    state,
                    Event::Ready {
                        tv_sec_hi: 0,
                        tv_sec_lo: 0,
                        tv_nsec: 0,
                    },
                );
            });

            let capture = state.result.unwrap().unwrap();
            let image = image::load_from_memory(&capture.png).unwrap().to_rgb8();
            assert_eq!(image.dimensions(), (1, 2));
            assert_eq!(image.into_raw(), expected_rows.concat(), "{flags:?}");
        }
    }

    #[test]
    fn output_discovery_shares_the_registry_deadline() {
        let (client, mut server) = UnixStream::pair().unwrap();
        server
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let connection = Connection::from_socket(client).unwrap();
        let (ready, started) = std::sync::mpsc::sync_channel(0);
        let (begin, deadline_from_client) = std::sync::mpsc::sync_channel::<Instant>(1);
        let peer = thread::spawn(move || {
            ready.send(()).unwrap();
            let deadline = deadline_from_client.recv().unwrap();
            // Each wl_display request has a header and a new object ID.
            let mut requests = [0; 24];
            server.read_exact(&mut requests).unwrap();
            let registry = u32::from_ne_bytes(requests[8..12].try_into().unwrap());
            let sync = u32::from_ne_bytes(requests[20..24].try_into().unwrap());
            announce_global(&mut server, registry, 1, "wl_shm");
            announce_global(&mut server, registry, 2, "zwlr_screencopy_manager_v1");
            thread::sleep(Duration::from_millis(350));
            send_event(&mut server, sync, 0, &0u32.to_ne_bytes()).unwrap();

            // Read bindings and the next sync, then send its reply just
            // after the overall deadline. There are no wl_output globals,
            // so accepting this reply would report OutputMissing.
            let output_sync = loop {
                let mut header = [0; 8];
                server.read_exact(&mut header).unwrap();
                let object = u32::from_ne_bytes(header[..4].try_into().unwrap());
                let kind = u32::from_ne_bytes(header[4..].try_into().unwrap());
                let mut body = vec![0; (kind >> 16) as usize - 8];
                server.read_exact(&mut body).unwrap();
                if object == 1 && kind as u16 == 0 {
                    break u32::from_ne_bytes(body.try_into().unwrap());
                }
            };
            thread::sleep(
                (deadline + Duration::from_millis(40)).saturating_duration_since(Instant::now()),
            );
            send_event(&mut server, output_sync, 0, &0u32.to_ne_bytes()).unwrap();
        });
        started.recv().unwrap();
        let deadline = Instant::now() + Duration::from_millis(1500);
        begin.send(deadline).unwrap();
        let result = Screencopy::capture_on(&connection, "test", None, false, deadline);
        peer.join().unwrap();
        assert!(
            matches!(result, Err(CaptureError::TimedOut)),
            "expected capture to time out during output discovery"
        );
    }

    #[test]
    fn a_frame_answered_after_the_deadline_is_not_taken() {
        let (connection, mut compositor) =
            ScriptedCompositor::pair(Duration::from_secs(5)).unwrap();
        let started = Instant::now();
        let deadline = started + Duration::from_secs(2);
        // Late, so that the frame's wait given a deadline of its own would
        // still be open when the frame is answered, and early enough that a
        // peer thread started late still answers within the deadline.
        let answer_at = started + Duration::from_secs(1);
        let peer = thread::spawn(move || {
            let registry = compositor.read_until_sync().unwrap();
            let id = registry.registry().unwrap();
            compositor.global(id, 1, "wl_shm", 1).unwrap();
            compositor
                .global(id, 2, "zwlr_screencopy_manager_v1", 3)
                .unwrap();
            compositor.global(id, 3, "wl_output", 4).unwrap();
            compositor.done(&registry).unwrap();

            let outputs = compositor.read_until_sync().unwrap();
            let manager = outputs.bound("zwlr_screencopy_manager_v1").unwrap();
            let output = outputs.bound("wl_output").unwrap();
            let mut geometry = Vec::new();
            for word in [0i32, 0, 0, 0, 0] {
                geometry.extend_from_slice(&word.to_ne_bytes());
            }
            push_string(&mut geometry, "make");
            push_string(&mut geometry, "model");
            geometry.extend_from_slice(&0i32.to_ne_bytes());
            compositor.event(output, 0, &geometry).unwrap();
            let mut name = Vec::new();
            push_string(&mut name, "test");
            compositor.event(output, 4, &name).unwrap();
            thread::sleep(answer_at.saturating_duration_since(Instant::now()));
            compositor.done(&outputs).unwrap();

            let frame = loop {
                let request = compositor.read_request().unwrap();
                if request.object == manager && request.opcode == 0 {
                    break request.word(0);
                }
            };
            thread::sleep(
                (deadline + Duration::from_millis(40)).saturating_duration_since(Instant::now()),
            );
            // A frame that failed. Taken, it would be CompositorFailed.
            compositor.event(frame, 3, &[]).unwrap();
        });
        let result = Screencopy::capture_on(&connection, "test", None, false, deadline);
        let took = started.elapsed();
        peer.join().unwrap();
        assert!(
            matches!(result, Err(CaptureError::TimedOut)),
            "expected the frame's wait to time out"
        );
        assert!(took < Duration::from_millis(2500), "took {took:?}");
    }

    #[test]
    fn capture_times_out_before_a_silent_registry_can_block_it() {
        let (client, _server) = UnixStream::pair().unwrap();
        let connection = Connection::from_socket(client).unwrap();
        let deadline = Instant::now() + Duration::from_millis(30);
        let result = Screencopy::capture_on(&connection, "test", None, false, deadline);

        assert!(matches!(result, Err(CaptureError::TimedOut)));
        assert!(Instant::now() >= deadline);
    }
}
