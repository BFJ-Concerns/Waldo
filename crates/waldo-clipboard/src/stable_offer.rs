use std::{
    io::Write,
    io::{ErrorKind, Read},
    net::Shutdown,
    os::fd::{AsFd, OwnedFd},
    os::unix::net::UnixStream,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, RecvTimeoutError, Sender, SyncSender, channel, sync_channel},
    },
    thread,
    time::{Duration, Instant},
};

use nix::{
    fcntl::{FcntlArg, OFlag, fcntl},
    poll::PollFlags,
};
use waldo_controller::ExecutionToken;
use waldo_endpoints::{DesktopEndpoints, WaylandConnectError, deadline::ready_events};
use waldo_protocol::ProtocolError;
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, event_created_child,
    protocol::{
        wl_callback::{self, WlCallback},
        wl_registry::{self, WlRegistry},
        wl_seat::WlSeat,
    },
};
use wayland_protocols::ext::data_control::v1::client::{
    ext_data_control_device_v1::{self, ExtDataControlDeviceV1},
    ext_data_control_manager_v1::ExtDataControlManagerV1,
    ext_data_control_offer_v1::{self, ExtDataControlOfferV1},
    ext_data_control_source_v1::{self, ExtDataControlSourceV1},
};
use wayland_protocols_wlr::data_control::v1::client::{
    zwlr_data_control_device_v1::{self, ZwlrDataControlDeviceV1},
    zwlr_data_control_manager_v1::ZwlrDataControlManagerV1,
    zwlr_data_control_offer_v1::{self, ZwlrDataControlOfferV1},
    zwlr_data_control_source_v1::{self, ZwlrDataControlSourceV1},
};

use crate::paste_wait::{PasteProgress, PasteWait};

const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a consumer may leave an offer it asked for unread before its
/// transfer is abandoned. The worker that serves the offer answers nothing
/// else while it writes, so a consumer that stops reading would otherwise
/// hold it, and the paste and the Stop that wait on it, for as long as the
/// consumer stays stopped.
const TRANSFER_STALL_LIMIT: Duration = Duration::from_secs(1);
/// How often a transfer waiting on its consumer looks for the consumers
/// having been dismissed.
const DISMISSAL_POLL: Duration = Duration::from_millis(20);
/// How often a wait that a Stop also ends looks for the Stop.
const STOP_POLL: Duration = Duration::from_millis(50);
/// How often a wait for the application pasted into looks for its read.
const PASTE_POLL: Duration = Duration::from_millis(10);
const MAX_ROUNDTRIP_EVENTS: usize = 65_536;

/// A named seat on one desktop's compositor: where every clipboard
/// operation of a [`crate::ClipboardExecutor`] is directed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Seat {
    pub(crate) endpoints: DesktopEndpoints,
    pub(crate) name: String,
}

/// A Wayland connection whose globals and named seats have been read.
struct Discovered {
    connection: Connection,
    queue: EventQueue<OfferState>,
    registry: WlRegistry,
    state: OfferState,
}

/// Connects, then reads the globals and every seat's name within the
/// deadline: the setup every clipboard operation starts from.
fn discover(
    endpoints: &DesktopEndpoints,
    state: OfferState,
    deadline: Instant,
    purpose: &str,
    cancellation: Option<&ExecutionToken>,
) -> Result<Discovered, ProtocolError> {
    let connection = endpoints
        .connect_wayland_while(deadline, |_retrying| {
            #[cfg(test)]
            if _retrying && let Some(mut callback) = ON_FULL_QUEUE.take() {
                callback();
                ON_FULL_QUEUE.set(Some(callback));
            }
            !cancellation.is_some_and(ExecutionToken::is_cancelled)
        })
        .or_else(|error| {
            require_not_cancelled(cancellation)?;
            Err(match error {
                WaylandConnectError::Missing(missing) => {
                    ProtocolError::unsupported_capability(format!("connect to Wayland: {missing}"))
                }
                error => {
                    ProtocolError::backend_failure(format!("connect to Wayland: {error}"), true)
                }
            })
        })?;
    let queue = connection.new_event_queue::<OfferState>();
    let qh = queue.handle();
    let registry = connection.display().get_registry(&qh, ());
    let mut discovered = Discovered {
        connection,
        queue,
        registry,
        state,
    };
    #[cfg(test)]
    {
        discovered.state.bind_wlr = endpoints.wayland_socket().is_ok_and(|socket| {
            WLR_DESKTOPS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .any(|desktop| desktop == socket)
        });
    }
    discovered.roundtrip(
        deadline,
        &format!("discover Wayland globals {purpose}"),
        cancellation,
    )?;
    bind_seats(&discovered.registry, &qh, &mut discovered.state);
    discovered.roundtrip(
        deadline,
        &format!("read Wayland seat names {purpose}"),
        cancellation,
    )?;
    Ok(discovered)
}

/// The data-control manager the compositor offers, preferring the
/// standard ext protocol over the wlr one.
enum DataControlManager {
    Ext(ExtDataControlManagerV1),
    Wlr(ZwlrDataControlManagerV1),
}

impl Discovered {
    fn roundtrip(
        &mut self,
        deadline: Instant,
        operation: &str,
        cancellation: Option<&ExecutionToken>,
    ) -> Result<(), ProtocolError> {
        bounded_roundtrip(
            &self.connection,
            &mut self.queue,
            &mut self.state,
            deadline,
            operation,
            cancellation,
        )
    }

    fn acknowledge_selection(
        &mut self,
        deadline: Instant,
        operation: &str,
    ) -> Result<(), ProtocolError> {
        #[cfg(test)]
        if self.state.lose_selection_acknowledgement {
            self.queue.flush().map_err(|error| {
                ProtocolError::backend_failure(
                    format!("{operation}: flush selection: {error}"),
                    true,
                )
            })?;
            let socket = self.connection.as_fd().try_clone_to_owned().unwrap();
            UnixStream::from(socket).shutdown(Shutdown::Both).unwrap();
        }
        self.roundtrip(deadline, operation, None)?;
        self.require_live_device(operation)
    }

    fn has_data_control(&self) -> bool {
        self.state.globals.iter().any(|global| {
            matches!(
                global.interface.as_str(),
                "ext_data_control_manager_v1" | "zwlr_data_control_manager_v1"
            )
        })
    }

    fn seat(&self, seat_name: &str) -> Option<WlSeat> {
        self.state
            .seats
            .iter()
            .find(|seat| seat.name.as_deref() == Some(seat_name))
            .map(|seat| seat.proxy.clone())
    }

    fn data_control_manager(&self) -> Option<DataControlManager> {
        let qh = self.queue.handle();
        let global = |interface: &str| {
            self.state
                .globals
                .iter()
                .find(|global| global.interface == interface)
                .cloned()
        };
        #[cfg(test)]
        let prefer_ext = !self.state.bind_wlr;
        #[cfg(not(test))]
        let prefer_ext = true;
        if prefer_ext && let Some(global) = global("ext_data_control_manager_v1") {
            return Some(DataControlManager::Ext(self.registry.bind(
                global.name,
                global.version.min(1),
                &qh,
                (),
            )));
        }
        global("zwlr_data_control_manager_v1").map(|global| {
            #[cfg(test)]
            WLR_BINDS.fetch_add(1, Ordering::AcqRel);
            DataControlManager::Wlr(
                self.registry
                    .bind(global.name, global.version.min(2), &qh, ()),
            )
        })
    }

    /// Fails when the compositor ended Waldo's data-control device, which
    /// no longer reports the clipboard after that.
    fn require_live_device(&self, operation: &str) -> Result<(), ProtocolError> {
        if self.state.device_finished {
            return Err(ProtocolError::backend_failure(
                format!("{operation}: the compositor ended Waldo's clipboard data control"),
                true,
            ));
        }
        Ok(())
    }
}

/// Finds the seat the regular clipboard is read and owned on, and proves
/// that Waldo's data-control device can be opened on it.
pub(crate) fn probe(endpoints: &DesktopEndpoints) -> Result<Seat, ProtocolError> {
    let deadline = Instant::now() + SNAPSHOT_TIMEOUT;
    let discovered = discover(
        endpoints,
        OfferState::default(),
        deadline,
        "for the clipboard",
        None,
    )?;
    if !discovered.has_data_control() {
        return Err(ProtocolError::unsupported_capability(
            "stable clipboard preservation requires a Wayland seat and ext-data-control or wlr-data-control",
        ));
    }
    let name = discovered
        .state
        .seats
        .iter()
        .find_map(|seat| seat.name.clone())
        .ok_or_else(|| {
            ProtocolError::unsupported_capability(
                "clipboard preservation requires a named Wayland seat",
            )
        })?;
    let seat = Seat {
        endpoints: endpoints.clone(),
        name,
    };
    open_device(&seat, deadline, "open clipboard data control", None)?;
    Ok(seat)
}

/// Connects and opens Waldo's data-control device on `seat`, returning
/// once the compositor has sent the device's current selection.
fn open_device(
    seat: &Seat,
    deadline: Instant,
    operation: &str,
    cancellation: Option<&ExecutionToken>,
) -> Result<(Discovered, DataControlDevice), ProtocolError> {
    let mut discovered = discover(
        &seat.endpoints,
        OfferState::default(),
        deadline,
        "for the clipboard",
        cancellation,
    )?;
    let seat_name = &seat.name;
    let wl_seat = discovered.seat(seat_name).ok_or_else(|| {
        ProtocolError::unsupported_capability(format!(
            "configured clipboard seat {seat_name:?} is no longer available"
        ))
    })?;
    let qh = discovered.queue.handle();
    let device = discovered
        .data_control_manager()
        .ok_or_else(|| {
            ProtocolError::unsupported_capability(
                "stable clipboard preservation requires ext-data-control or wlr-data-control",
            )
        })?
        .get_data_device(&wl_seat, &qh);
    discovered.roundtrip(deadline, operation, cancellation)?;
    // A device the compositor ended reports no selection, which would
    // otherwise read as an empty clipboard.
    discovered.require_live_device(operation)?;
    Ok((discovered, device))
}

/// Waldo's data-control device on one seat, under whichever protocol the
/// compositor offers.
enum DataControlDevice {
    Ext(ExtDataControlDeviceV1),
    Wlr(ZwlrDataControlDeviceV1),
}

impl DataControlDevice {
    /// Asks the compositor to empty the clipboard.
    fn clear_selection(&self) {
        match self {
            Self::Ext(device) => device.set_selection(None),
            Self::Wlr(device) => device.set_selection(None),
        }
    }
}

impl DataControlManager {
    fn get_data_device(&self, seat: &WlSeat, qh: &QueueHandle<OfferState>) -> DataControlDevice {
        match self {
            Self::Ext(manager) => DataControlDevice::Ext(manager.get_data_device(seat, qh, ())),
            Self::Wlr(manager) => DataControlDevice::Wlr(manager.get_data_device(seat, qh, ())),
        }
    }

    /// Creates a source offering `mime_types`, in order, and a device on
    /// `seat` to claim the clipboard with it, without claiming it yet.
    fn prepare_claim<'a>(
        &self,
        seat: &WlSeat,
        qh: &QueueHandle<OfferState>,
        mime_types: impl IntoIterator<Item = &'a str>,
    ) -> PreparedClaim {
        match self {
            Self::Ext(manager) => {
                let source = manager.create_data_source(qh, ());
                for mime_type in mime_types {
                    source.offer(mime_type.to_owned());
                }
                let device = manager.get_data_device(seat, qh, ());
                PreparedClaim::Ext { device, source }
            }
            Self::Wlr(manager) => {
                let source = manager.create_data_source(qh, ());
                for mime_type in mime_types {
                    source.offer(mime_type.to_owned());
                }
                let device = manager.get_data_device(seat, qh, ());
                PreparedClaim::Wlr { device, source }
            }
        }
    }
}

/// A source and the device that will set it as the clipboard, made under
/// one protocol so that neither can be paired with the other's.
enum PreparedClaim {
    Ext {
        device: ExtDataControlDeviceV1,
        source: ExtDataControlSourceV1,
    },
    Wlr {
        device: ZwlrDataControlDeviceV1,
        source: ZwlrDataControlSourceV1,
    },
}

impl PreparedClaim {
    /// Asks the compositor to make the source the clipboard, and returns
    /// the source for keeping alive. The compositor has not answered yet.
    /// A roundtrip after this shows the request was received and the device
    /// is still live, not that the source still owns the clipboard: another
    /// owner may have replaced it since, which the source's cancellation
    /// records.
    fn claim(self) -> ClipboardSource {
        match self {
            Self::Ext { device, source } => {
                device.set_selection(Some(&source));
                ClipboardSource::Ext { _proxy: source }
            }
            Self::Wlr { device, source } => {
                device.set_selection(Some(&source));
                ClipboardSource::Wlr { _proxy: source }
            }
        }
    }
}

/// Empties the clipboard on `seat`, so that it offers nothing.
pub(crate) fn clear(seat: &Seat) -> Result<(), ProtocolError> {
    clear_if(seat, None, |_| Ok(true))
}

fn clear_if(
    seat: &Seat,
    cancellation: Option<&ExecutionToken>,
    before_claim: impl FnOnce(Instant) -> Result<bool, ProtocolError>,
) -> Result<(), ProtocolError> {
    let deadline = Instant::now() + SNAPSHOT_TIMEOUT;
    let (mut discovered, device) =
        open_device(seat, deadline, "open clipboard to clear it", cancellation)?;
    #[cfg(test)]
    {
        discovered.state.lose_selection_acknowledgement = LOSE_SELECTION_ACKNOWLEDGEMENT.take();
    }
    if !before_claim(deadline)? {
        return Ok(());
    }
    device.clear_selection();
    discovered.acknowledge_selection(deadline, "clear the clipboard")
}

pub(crate) fn selection_is_empty(seat: &Seat) -> Result<bool, ProtocolError> {
    let (discovered, _device) = open_device(
        seat,
        Instant::now() + SNAPSHOT_TIMEOUT,
        "inspect current clipboard selection",
        None,
    )?;
    Ok(discovered.state.selection.is_none())
}

pub(crate) fn snapshot(
    seat: &Seat,
    max_bytes: usize,
) -> Result<Vec<(String, Vec<u8>)>, ProtocolError> {
    read_offer(seat, max_bytes, None, None)
}

/// Reads one representation of the clipboard: the offered type that
/// [`offered_type`] gives for `mime_type`, returned with its bytes.
pub(crate) fn read(
    seat: &Seat,
    mime_type: &str,
    max_bytes: usize,
    cancellation: &ExecutionToken,
) -> Result<(String, Vec<u8>), ProtocolError> {
    read_offer(seat, max_bytes, Some(mime_type), Some(cancellation))?
        .pop()
        .ok_or_else(|| ProtocolError::backend_failure("the Wayland clipboard is empty", true))
}

/// The offered type a read of `requested` takes: `requested` itself where
/// the clipboard offers it. A `text/*` type asked for with no parameter is
/// otherwise answered from the same type offered as `charset=utf-8` and
/// nothing else, which is how GTK offers text and holds the bytes Waldo
/// reads a text type without a charset as. No other charset stands in: its
/// bytes would mean something else under the type that was asked for.
fn offered_type<'a>(requested: &str, offered: &'a [String]) -> Option<&'a str> {
    if let Some(exact) = offered.iter().find(|offered| *offered == requested) {
        return Some(exact);
    }
    let is_text = requested
        .get(.."text/".len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("text/"));
    if !is_text || requested.contains(';') {
        return None;
    }
    offered
        .iter()
        .find(|offered| {
            let Some((media_type, parameter)) = offered.split_once(';') else {
                return false;
            };
            let Some((name, value)) = parameter.split_once('=') else {
                return false;
            };
            let value = value.trim().trim_matches('"');
            media_type.trim().eq_ignore_ascii_case(requested)
                && name.trim().eq_ignore_ascii_case("charset")
                && (value.eq_ignore_ascii_case("utf-8") || value.eq_ignore_ascii_case("utf8"))
        })
        .map(String::as_str)
}

/// How many offered types a refusal names, and how long a name it gives
/// in full: the names are the clipboard owner's, in number and in length.
const NAMED_OFFERED_TYPES: usize = 16;
const NAMED_TYPE_BYTES: usize = 96;

/// Refuses a read of a type the clipboard does not offer, naming the types
/// it does offer so the caller can ask for one of them.
fn not_offered(requested: &str, offered: &[String]) -> ProtocolError {
    let named: Vec<String> = offered
        .iter()
        .take(NAMED_OFFERED_TYPES)
        .map(|mime_type| {
            let mut end = mime_type.len().min(NAMED_TYPE_BYTES);
            while !mime_type.is_char_boundary(end) {
                end -= 1;
            }
            let cut = if end < mime_type.len() { "…" } else { "" };
            format!("{:?}{cut}", &mime_type[..end])
        })
        .collect();
    let more = match offered.len().saturating_sub(named.len()) {
        0 => String::new(),
        more => format!(" and {more} more"),
    };
    ProtocolError::backend_failure(
        format!(
            "the clipboard does not offer {requested:?}; it offers {}{more}",
            named.join(", ")
        ),
        true,
    )
}

fn read_offer(
    seat: &Seat,
    max_bytes: usize,
    requested_mime: Option<&str>,
    cancellation: Option<&ExecutionToken>,
) -> Result<Vec<(String, Vec<u8>)>, ProtocolError> {
    let deadline = Instant::now() + SNAPSHOT_TIMEOUT;
    let (discovered, _device) =
        open_device(seat, deadline, "read current clipboard offer", cancellation)?;
    read_open_offer(
        discovered,
        max_bytes,
        requested_mime,
        cancellation,
        deadline,
    )
    .map(|(representations, _)| representations)
}

pub(crate) struct PasteSelection {
    discovered: Discovered,
    generation: u64,
}

type Representations = Vec<(String, Vec<u8>)>;

pub(crate) fn snapshot_for_paste(
    seat: &Seat,
    max_bytes: usize,
    cancellation: &ExecutionToken,
) -> Result<(Representations, PasteSelection), ProtocolError> {
    let deadline = Instant::now() + SNAPSHOT_TIMEOUT;
    let (discovered, _) = open_device(
        seat,
        deadline,
        "read current clipboard offer",
        Some(cancellation),
    )?;
    let generation = discovered.state.selection_generation;
    let (representations, discovered) =
        read_open_offer(discovered, max_bytes, None, Some(cancellation), deadline)?;
    Ok((
        representations,
        PasteSelection {
            discovered,
            generation,
        },
    ))
}

impl PasteSelection {
    fn confirm(
        &mut self,
        deadline: Instant,
        cancellation: &ExecutionToken,
    ) -> Result<(), ProtocolError> {
        let operation = "confirm the clipboard is still safe to replace";
        self.discovered
            .roundtrip(deadline, operation, Some(cancellation))?;
        self.discovered.require_live_device(operation)?;
        require_selection_generation(&self.discovered.state, self.generation)
    }
}

fn require_selection_generation(state: &OfferState, generation: u64) -> Result<(), ProtocolError> {
    if state.selection_generation != generation {
        return Err(ProtocolError::backend_failure(
            "clipboard ownership changed while Waldo was preserving the offer",
            true,
        ));
    }
    Ok(())
}

fn read_open_offer(
    mut discovered: Discovered,
    max_bytes: usize,
    requested_mime: Option<&str>,
    cancellation: Option<&ExecutionToken>,
    deadline: Instant,
) -> Result<(Representations, Discovered), ProtocolError> {
    let state = &discovered.state;
    let Some(selection) = state.selection.clone() else {
        return Ok((Vec::new(), discovered));
    };
    let generation = state.selection_generation;
    let mime_types = state
        .offers
        .iter()
        .find(|offer| offer.proxy.id() == selection.id())
        .map(|offer| offer.mime_types.clone())
        .ok_or_else(|| {
            ProtocolError::backend_failure("clipboard selection omitted its data offer", true)
        })?;
    let mime_types = match requested_mime {
        Some(mime) => match offered_type(mime, &mime_types) {
            Some(offered) => vec![offered.to_owned()],
            None => return Err(not_offered(mime, &mime_types)),
        },
        None => mime_types,
    };
    let mut representations = Vec::with_capacity(mime_types.len());
    let mut total = 0_usize;
    for mime_type in mime_types {
        let (reader, writer) = UnixStream::pair().map_err(|error| {
            ProtocolError::backend_failure(format!("create clipboard transfer pipe: {error}"), true)
        })?;
        selection.receive(mime_type.clone(), writer.as_fd());
        discovered.connection.flush().map_err(|error| {
            ProtocolError::backend_failure(
                format!("request clipboard representation: {error}"),
                true,
            )
        })?;
        drop(writer);

        let remaining = max_bytes.saturating_sub(total);
        let data = read_representation(reader, remaining, deadline, cancellation)?;
        total = total.saturating_add(data.len());
        if total > max_bytes {
            return Err(ProtocolError::unsupported_capability(
                match requested_mime {
                    Some(_) => {
                        format!("clipboard value exceeds Waldo's {max_bytes}-byte transfer limit")
                    }
                    None => format!(
                        "clipboard representations exceed Waldo's {max_bytes}-byte restoration limit"
                    ),
                },
            ));
        }
        representations.push((mime_type, data));
    }

    // A read is complete at EOF. Only a preservation snapshot also needs
    // the original owner to remain the selection throughout the transfers.
    if requested_mime.is_some() {
        return Ok((representations, discovered));
    }
    let operation = "confirm stable clipboard offer generation";
    discovered.roundtrip(deadline, operation, cancellation)?;
    discovered.require_live_device(operation)?;
    require_selection_generation(&discovered.state, generation)?;

    Ok((representations, discovered))
}

/// Owns the clipboard with these representations, served until another
/// owner replaces them.
pub(crate) fn publish(
    seat: &Seat,
    representations: Vec<(String, Vec<u8>)>,
) -> Result<Publication, ProtocolError> {
    publish_offer(seat, representations, None, None, |_| Ok(true))?
        .ok_or_else(|| ProtocolError::internal("unguarded clipboard publication was skipped"))
}

/// Restores the previous offer only while the temporary source still owns
/// the clipboard. A failed acknowledgement leaves the change uncertain.
///
/// With no `cancellation` this is the attempt at the lease's end: the last
/// one, which a Stop waits for and nothing can cut short. The worker that
/// says who owns the clipboard also writes the temporary text to whoever
/// asked for it, so there it stops waiting for them. A reader that is slow
/// or has stopped would otherwise use up the attempt's time, and what the
/// clipboard held before the paste would be lost for the sake of text the
/// Stop has already interrupted.
pub(crate) fn restore_if_owned(
    seat: &Seat,
    representations: &[(String, Vec<u8>)],
    owner: &Publication,
    cancellation: Option<&ExecutionToken>,
) -> Result<Option<Publication>, (ProtocolError, bool)> {
    if owner.selection_lost() {
        return Ok(None);
    }
    if cancellation.is_none() {
        owner.dismiss_readers();
    }
    let attempted = Arc::new(AtomicBool::new(false));
    let mark = Arc::clone(&attempted);
    let owner = owner.clone();
    let claim_cancellation = cancellation.cloned();
    let before_claim = move |deadline| {
        let owned = owner.owns_selection(deadline, claim_cancellation.as_ref())?;
        require_not_cancelled(claim_cancellation.as_ref())?;
        require_deadline(deadline, "restore the clipboard")?;
        mark.store(owned, Ordering::Release);
        Ok(owned)
    };
    let result = if representations.is_empty() {
        clear_if(seat, cancellation, before_claim).map(|()| None)
    } else {
        publish_offer(
            seat,
            representations.to_vec(),
            None,
            cancellation,
            before_claim,
        )
    };
    result.map_err(|error| (error, attempted.load(Ordering::Acquire)))
}

/// Serves every reader while the paste holds its publication handle.
/// `application` is the process whose reads are those of the application
/// pasted into, where one is known.
pub(crate) fn publish_temporary(
    seat: &Seat,
    representations: Representations,
    application: Option<u32>,
    mut selection: PasteSelection,
    cancellation: &ExecutionToken,
) -> Result<Publication, (ProtocolError, bool)> {
    let attempted = Arc::new(AtomicBool::new(false));
    let marking = Arc::clone(&attempted);
    let claim_cancellation = cancellation.clone();
    publish_offer(
        seat,
        representations,
        Some(PasteWait::new(application)),
        Some(cancellation),
        move |deadline| {
            selection.confirm(deadline, &claim_cancellation)?;
            require_deadline(deadline, "publish temporary clipboard offer")?;
            require_not_cancelled(Some(&claim_cancellation))?;
            marking.store(true, Ordering::Release);
            Ok(true)
        },
    )
    .and_then(|publication| {
        publication.ok_or_else(|| ProtocolError::internal("temporary publication was skipped"))
    })
    .map_err(|error| (error, attempted.load(Ordering::Acquire)))
}

fn publish_offer(
    seat: &Seat,
    representations: Representations,
    paste: Option<PasteWait>,
    cancellation: Option<&ExecutionToken>,
    before_claim: impl FnOnce(Instant) -> Result<bool, ProtocolError> + Send + 'static,
) -> Result<Option<Publication>, ProtocolError> {
    let seat = seat.clone();
    let cancellation = cancellation.cloned();
    let (probe_tx, probe_rx) = channel();
    let paste = paste.map(Arc::new);
    let temporary = paste.is_some();
    let publication = Publication {
        failure: Arc::new(Mutex::new(None)),
        transferred: Arc::new(AtomicBool::new(false)),
        selection_lost: Arc::new(AtomicBool::new(false)),
        worker_ended: Arc::new(AtomicBool::new(false)),
        readers_dismissed: Arc::new(AtomicBool::new(false)),
        scope: temporary.then(Arc::default),
        probe: temporary.then_some(probe_tx),
        paste: paste.clone(),
    };
    let scope = publication.scope.as_ref().map(Arc::downgrade);
    let prepare_scope = scope.clone();
    let failure = Arc::clone(&publication.failure);
    let transferred = Arc::clone(&publication.transferred);
    let selection_lost = Arc::clone(&publication.selection_lost);
    let worker_ended = Arc::clone(&publication.worker_ended);
    let readers_dismissed = Arc::clone(&publication.readers_dismissed);
    #[cfg(test)]
    let lose_selection_acknowledgement = LOSE_SELECTION_ACKNOWLEDGEMENT.take();
    #[cfg(test)]
    let census = OFFER_CENSUS.take();
    let claimed = coordinate_publication(
        SNAPSHOT_TIMEOUT,
        move |deadline| {
            prepare_publication(
                &seat,
                OfferState {
                    publication: representations,
                    transferred: Some(transferred),
                    paste,
                    selection_lost: Some(selection_lost),
                    readers_dismissed,
                    #[cfg(test)]
                    lose_selection_acknowledgement,
                    #[cfg(test)]
                    census,
                    ..OfferState::default()
                },
                deadline,
                prepare_scope.as_ref(),
                cancellation.as_ref(),
                before_claim,
            )
        },
        move |mut discovered| {
            if let Err(error) =
                serve_owned_publication(&mut discovered, scope.as_ref(), &probe_rx, &failure)
            {
                *failure
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(error);
            }
            drop(discovered);
            if let Some(scope) = scope.as_ref().and_then(Weak::upgrade) {
                scope
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take();
            }
            worker_ended.store(true, Ordering::Release);
        },
    )?;
    Ok(claimed.then_some(publication))
}

fn coordinate_publication<T, Prepare, Serve>(
    timeout: Duration,
    prepare: Prepare,
    serve: Serve,
) -> Result<bool, ProtocolError>
where
    T: Send + 'static,
    Prepare: FnOnce(Instant) -> Result<Option<T>, ProtocolError> + Send + 'static,
    Serve: FnOnce(T) + Send + 'static,
{
    let deadline = Instant::now() + timeout;
    let (ready_tx, ready_rx) = sync_channel(1);
    let (accept_tx, accept_rx) = sync_channel(0);
    let worker = thread::spawn(move || match prepare(deadline) {
        Ok(prepared) => {
            if ready_tx.send(Ok(prepared.is_some())).is_ok()
                && accept_rx.recv().is_ok()
                && let Some(prepared) = prepared
            {
                serve(prepared);
            }
        }
        Err(error) => {
            let _ = ready_tx.send(Err(error));
        }
    });
    let remaining = deadline.saturating_duration_since(Instant::now());
    match ready_rx.recv_timeout(remaining) {
        Ok(Ok(claimed)) => {
            if accept_tx.send(()).is_err() {
                worker.join().map_err(|_| {
                    ProtocolError::backend_failure(
                        "prepare ordered clipboard publication: worker panicked",
                        true,
                    )
                })?;
                return Err(ProtocolError::backend_failure(
                    "prepare ordered clipboard publication: worker exited before acceptance",
                    true,
                ));
            }
            drop(worker);
            Ok(claimed)
        }
        Ok(Err(error)) => {
            drop(accept_tx);
            worker.join().map_err(|_| {
                ProtocolError::backend_failure(
                    "prepare ordered clipboard publication: worker panicked",
                    true,
                )
            })?;
            Err(error)
        }
        Err(error) => {
            drop(accept_tx);
            worker.join().map_err(|_| {
                ProtocolError::backend_failure(
                    "prepare ordered clipboard publication: worker panicked",
                    true,
                )
            })?;
            Err(ProtocolError::backend_failure(
                format!("acknowledge ordered clipboard publication: {error}"),
                true,
            ))
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Publication {
    failure: Arc<Mutex<Option<ProtocolError>>>,
    transferred: Arc<AtomicBool>,
    // Temporary sources live while a handle holds this scope. The socket
    // lets cleanup disconnect the source without waiting for its worker.
    scope: Option<Arc<Mutex<Option<UnixStream>>>>,
    selection_lost: Arc<AtomicBool>,
    probe: Option<Sender<OwnershipProbe>>,
    worker_ended: Arc<AtomicBool>,
    /// Set once the worker is to wait for no consumer any longer.
    readers_dismissed: Arc<AtomicBool>,
    /// What a temporary offer's paste still owes its application.
    paste: Option<Arc<PasteWait>>,
}

struct OwnershipProbe {
    deadline: Instant,
    answer: SyncSender<Result<bool, ProtocolError>>,
    cancellation: Option<ExecutionToken>,
}

impl Publication {
    pub(crate) fn paste_progress(&self) -> PasteProgress {
        PasteProgress {
            read: self.transferred.load(Ordering::Acquire),
            over: !self.is_serving() || self.paste.as_ref().is_none_or(|paste| paste.is_over()),
        }
    }

    /// Starts the time the application has to ask for the paste.
    pub(crate) fn start_paste(&self) {
        if let Some(paste) = &self.paste {
            paste.start();
        }
    }

    /// Records that the application is known to have the text.
    pub(crate) fn finish_paste(&self) {
        if let Some(paste) = &self.paste {
            paste.record_taken();
        }
    }

    /// Waits until the paste owes its application nothing more, or for a
    /// Stop where `cancellation` is given.
    pub(crate) fn wait_for_application(&self, cancellation: Option<&ExecutionToken>) {
        while !self.paste_progress().over && !cancellation.is_some_and(ExecutionToken::is_cancelled)
        {
            thread::sleep(PASTE_POLL);
        }
    }

    pub(crate) fn failure(&self) -> Option<ProtocolError> {
        self.failure
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Has the worker wait for no consumer from here on: one that has not
    /// taken all it asked for is left with what it has. A consumer still
    /// gets whatever it can take without being waited for.
    fn dismiss_readers(&self) {
        self.readers_dismissed.store(true, Ordering::Release);
    }

    /// Synchronises with the compositor on the source's connection, so
    /// a cancellation queued at the worker is observed before dispatch.
    fn owns_selection(
        &self,
        deadline: Instant,
        cancellation: Option<&ExecutionToken>,
    ) -> Result<bool, ProtocolError> {
        require_not_cancelled(cancellation)?;
        if self.selection_lost() {
            return Ok(false);
        }
        let probe = self.probe.as_ref().ok_or_else(|| {
            ProtocolError::internal("clipboard ownership check requires a temporary publication")
        })?;
        let (answer, result) = sync_channel(1);
        if probe
            .send(OwnershipProbe {
                deadline,
                answer,
                cancellation: cancellation.cloned(),
            })
            .is_ok()
        {
            loop {
                require_not_cancelled(cancellation)?;
                let wait = wait_end(deadline, cancellation);
                match result.recv_timeout(wait.saturating_duration_since(Instant::now())) {
                    Ok(result) => {
                        return if self.selection_lost() {
                            Ok(false)
                        } else {
                            result
                        };
                    }
                    Err(RecvTimeoutError::Timeout) if Instant::now() < deadline => {}
                    Err(_) => break,
                }
            }
        }
        if self.selection_lost() {
            return Ok(false);
        }
        Err(self.failure().unwrap_or_else(|| {
            ProtocolError::backend_failure(
                "could not confirm ownership of the temporary clipboard offer",
                true,
            )
        }))
    }

    fn selection_lost(&self) -> bool {
        self.selection_lost.load(Ordering::Acquire)
    }

    /// Whether the worker answering this offer's transfers is still running.
    pub(crate) fn is_serving(&self) -> bool {
        !self.worker_ended.load(Ordering::Acquire)
    }

    pub(crate) fn ownership_unrecoverable(&self) -> bool {
        self.worker_ended.load(Ordering::Acquire) && !self.selection_lost()
    }

    pub(crate) fn confirm_temporary(
        &self,
        cancellation: &ExecutionToken,
    ) -> Result<(), ProtocolError> {
        if !self.owns_selection(Instant::now() + SNAPSHOT_TIMEOUT, Some(cancellation))? {
            return Err(offer_replaced());
        }
        self.check_temporary()
    }

    pub(crate) fn check_temporary(&self) -> Result<(), ProtocolError> {
        if self.selection_lost() {
            return Err(offer_replaced());
        }
        if let Some(error) = self.failure() {
            return Err(error);
        }
        Ok(())
    }

    /// Disconnects only this temporary source, even while its worker is
    /// waiting on Wayland. Another program's selection is unaffected.
    pub(crate) fn withdraw_temporary(&self) -> Result<(), ProtocolError> {
        if let Some(scope) = &self.scope
            && let Some(socket) = scope
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
        {
            match socket.shutdown(Shutdown::Both) {
                Ok(()) => {}
                Err(error) if error.kind() == ErrorKind::NotConnected => {}
                Err(error) => {
                    return Err(ProtocolError::backend_failure(
                        format!("withdraw the temporary clipboard offer: {error}"),
                        false,
                    ));
                }
            }
        }
        Ok(())
    }

    pub(crate) fn is_temporary(&self) -> bool {
        self.scope.is_some()
    }

    #[cfg(test)]
    pub(crate) fn refuse_ownership_probes_for_test(&mut self) {
        self.probe = None;
    }

    #[cfg(test)]
    pub(crate) fn replaced_for_test() -> Self {
        Self {
            failure: Arc::default(),
            transferred: Arc::default(),
            scope: Some(Arc::default()),
            selection_lost: Arc::new(AtomicBool::new(true)),
            probe: None,
            worker_ended: Arc::new(AtomicBool::new(true)),
            readers_dismissed: Arc::default(),
            paste: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn failed(error: ProtocolError) -> Self {
        Self {
            failure: Arc::new(Mutex::new(Some(error))),
            transferred: Arc::new(AtomicBool::new(false)),
            scope: None,
            selection_lost: Arc::default(),
            probe: None,
            worker_ended: Arc::new(AtomicBool::new(true)),
            readers_dismissed: Arc::default(),
            paste: None,
        }
    }
}

fn offer_replaced() -> ProtocolError {
    ProtocolError::backend_failure("clipboard ownership changed before paste dispatch", true)
}

fn serve_owned_publication(
    discovered: &mut Discovered,
    scope: Option<&Weak<Mutex<Option<UnixStream>>>>,
    probes: &Receiver<OwnershipProbe>,
    failure: &Mutex<Option<ProtocolError>>,
) -> Result<(), ProtocolError> {
    let poll_interval = if scope.is_some() {
        Duration::from_millis(10)
    } else {
        Duration::from_secs(1)
    };
    loop {
        if let Some(error) = discovered.state.publication_failure.take() {
            if scope.is_none() {
                return Err(error);
            }
            // Keep the source available for a guarded restoration.
            *failure
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(error);
        }
        if discovered.state.publication_cancelled
            || scope.is_some_and(|scope| scope.strong_count() == 0)
        {
            return Ok(());
        }
        discovered.require_live_device("serve ordered clipboard publication")?;
        if let Ok(probe) = probes.try_recv() {
            let operation = "confirm ownership of the temporary clipboard offer";
            let result = discovered
                .roundtrip(probe.deadline, operation, probe.cancellation.as_ref())
                .and_then(|()| discovered.require_live_device(operation))
                .map(|()| !discovered.state.publication_cancelled);
            let _ = probe.answer.send(result);
            continue;
        }
        let dispatched = discovered
            .queue
            .dispatch_pending(&mut discovered.state)
            .map_err(|error| {
                ProtocolError::backend_failure(
                    format!("serve ordered clipboard publication: dispatch events: {error}"),
                    true,
                )
            })?;
        if dispatched > 0 {
            continue;
        }
        discovered.queue.flush().map_err(|error| {
            ProtocolError::backend_failure(
                format!("serve ordered clipboard publication: flush requests: {error}"),
                true,
            )
        })?;
        let Some(read_guard) = discovered.queue.prepare_read() else {
            thread::sleep(Duration::from_millis(1));
            continue;
        };
        if poll_readable(
            read_guard.connection_fd(),
            Instant::now() + poll_interval,
            "serve ordered clipboard publication",
        )? {
            read_guard.read().map_err(|error| {
                ProtocolError::backend_failure(
                    format!("serve ordered clipboard publication: read events: {error}"),
                    true,
                )
            })?;
        }
    }
}

/// When a wait that lasts until `deadline` next has to look for a Stop: at
/// the deadline itself where no `cancellation` can end it.
fn wait_end(deadline: Instant, cancellation: Option<&ExecutionToken>) -> Instant {
    if cancellation.is_some() {
        deadline.min(Instant::now() + STOP_POLL)
    } else {
        deadline
    }
}

/// What `descriptor` became ready with before `until`, or `None` where that
/// passed first; each caller decides what a quiet wait means.
fn ready_before(
    descriptor: std::os::fd::BorrowedFd<'_>,
    events: PollFlags,
    until: Instant,
) -> std::io::Result<Option<PollFlags>> {
    match ready_events(descriptor, events, until, "the wait ended") {
        Ok(events) => Ok(Some(events)),
        Err(error) if error.kind() == ErrorKind::TimedOut => Ok(None),
        Err(error) => Err(error),
    }
}

/// Waits until `until` for `descriptor` to have events to read. Returns
/// `false` when the time passes with nothing to read, and fails when the
/// connection hangs up or errors.
fn poll_readable(
    descriptor: std::os::fd::BorrowedFd<'_>,
    until: Instant,
    operation: &str,
) -> Result<bool, ProtocolError> {
    let ready = ready_before(descriptor, PollFlags::POLLIN, until).map_err(|error| {
        ProtocolError::backend_failure(
            format!("{operation}: wait for Wayland events: {error}"),
            true,
        )
    })?;
    let Some(events) = ready else {
        return Ok(false);
    };
    if events.intersects(PollFlags::POLLERR | PollFlags::POLLHUP | PollFlags::POLLNVAL) {
        return Err(ProtocolError::backend_failure(
            format!("{operation}: Wayland connection became unavailable while waiting for events"),
            true,
        ));
    }
    if !events.contains(PollFlags::POLLIN) {
        return Err(ProtocolError::backend_failure(
            format!("{operation}: Wayland poll returned without readable events"),
            true,
        ));
    }
    Ok(true)
}

fn prepare_publication(
    seat: &Seat,
    state: OfferState,
    deadline: Instant,
    scope: Option<&Weak<Mutex<Option<UnixStream>>>>,
    cancellation: Option<&ExecutionToken>,
    before_claim: impl FnOnce(Instant) -> Result<bool, ProtocolError>,
) -> Result<Option<Discovered>, ProtocolError> {
    let mut discovered = discover(
        &seat.endpoints,
        state,
        deadline,
        "for clipboard publication",
        cancellation,
    )?;
    if let Some(scope) = scope.and_then(Weak::upgrade) {
        let socket = discovered
            .connection
            .as_fd()
            .try_clone_to_owned()
            .map_err(|error| {
                ProtocolError::backend_failure(
                    format!("retain the temporary clipboard connection: {error}"),
                    true,
                )
            })?;
        *scope
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(UnixStream::from(socket));
    }
    let seat_name = &seat.name;
    let seat = discovered.seat(seat_name).ok_or_else(|| {
        ProtocolError::unsupported_capability(format!(
            "clipboard seat {seat_name:?} is unavailable"
        ))
    })?;
    let qh = discovered.queue.handle();
    let claim = discovered
        .data_control_manager()
        .ok_or_else(|| {
            ProtocolError::unsupported_capability(
                "ordered clipboard publication requires ext-data-control or wlr-data-control",
            )
        })?
        .prepare_claim(
            &seat,
            &qh,
            discovered
                .state
                .publication
                .iter()
                .map(|(mime_type, _)| mime_type.as_str()),
        );
    require_deadline(deadline, "claim ordered clipboard publication")?;
    if !before_claim(deadline)? {
        return Ok(None);
    }
    discovered.state.owned_source = Some(claim.claim());
    discovered.acknowledge_selection(deadline, "acknowledge ordered clipboard publication")?;
    // A temporary source stays available for guarded restoration even if
    // an early consumer failed. Its worker reports that failure before dispatch.
    if scope.is_none()
        && let Some(error) = discovered.state.publication_failure.take()
    {
        return Err(error);
    }
    Ok(Some(discovered))
}

fn require_deadline(deadline: Instant, operation: &str) -> Result<(), ProtocolError> {
    if Instant::now() < deadline {
        Ok(())
    } else {
        Err(ProtocolError::backend_failure(
            format!("{operation} exceeded the {SNAPSHOT_TIMEOUT:?} clipboard snapshot limit"),
            true,
        ))
    }
}

impl OfferState {
    fn record_lost_selection(&mut self) {
        self.publication_cancelled = true;
        if let Some(lost) = &self.selection_lost {
            lost.store(true, Ordering::Release);
        }
    }

    fn record_completed_transfer(&self) {
        if let Some(transferred) = &self.transferred {
            transferred.store(true, Ordering::Release);
        }
    }

    fn record_data_offer(&mut self, proxy: ClipboardOffer) {
        self.offers.push(Offer {
            proxy,
            mime_types: Vec::new(),
        });
        #[cfg(test)]
        if let Some(census) = &self.census {
            census.announced.fetch_add(1, Ordering::AcqRel);
        }
        self.count_held_offers();
    }

    fn count_held_offers(&self) {
        #[cfg(test)]
        if let Some(census) = &self.census {
            census.held.store(self.offers.len(), Ordering::Release);
        }
    }

    /// Takes `offer` as the clipboard and lets go of the offer it replaces.
    fn record_selection(&mut self, offer: Option<ClipboardOffer>) {
        let replaced = std::mem::replace(&mut self.selection, offer);
        if let Some(replaced) = replaced
            && self.selection.as_ref().map(ClipboardOffer::id) != Some(replaced.id())
        {
            self.forget_offer(&replaced);
        }
        self.selection_generation = self.selection_generation.saturating_add(1);
    }

    /// Lets go of a primary selection's offer as soon as it is announced:
    /// Waldo reads and preserves only the regular clipboard, and the
    /// primary selection changes whenever someone selects text.
    fn record_primary_selection(&mut self, offer: Option<ClipboardOffer>) {
        if let Some(offer) = offer {
            self.forget_offer(&offer);
        }
    }

    /// Destroys `offer` and drops it from the offers this connection holds.
    fn forget_offer(&mut self, offer: &ClipboardOffer) {
        let id = offer.id();
        self.offers.retain(|known| known.proxy.id() != id);
        offer.destroy();
        self.count_held_offers();
    }

    fn record_offered_type(
        &mut self,
        offer: &wayland_client::backend::ObjectId,
        mime_type: String,
    ) {
        if let Some(offer) = self
            .offers
            .iter_mut()
            .find(|known| &known.proxy.id() == offer)
        {
            offer.mime_types.push(mime_type);
        }
    }

    /// Serves one consumer's request for a type Waldo publishes.
    fn serve_transfer(&mut self, mime_type: &str, fd: OwnedFd) {
        // Asked first, as the consumer closes its end once it has the text.
        let pasted = self
            .paste
            .clone()
            .filter(|paste| paste.is_for_application(&fd));
        match serve_publication(&self.publication, mime_type, fd, &self.readers_dismissed) {
            Ok(Transfer::Completed) => {
                self.record_completed_transfer();
                if let Some(paste) = pasted {
                    paste.record_taken();
                }
            }
            Ok(Transfer::Abandoned) => {}
            Err(error) => self.publication_failure = Some(error),
        }
    }
}

/// How one consumer's transfer request ended.
#[derive(Debug, PartialEq)]
enum Transfer {
    Completed,
    /// The consumer closed its end before reading everything.
    Abandoned,
}

#[cfg(test)]
thread_local! {
    pub(crate) static ON_FULL_QUEUE: std::cell::Cell<Option<Box<dyn FnMut()>>> = const {
        std::cell::Cell::new(None)
    };
    pub(crate) static LOSE_SELECTION_ACKNOWLEDGEMENT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Given to the next publication made on this thread, which counts on
    /// it the offers its connection is told of and the offers it holds.
    pub(crate) static OFFER_CENSUS: std::cell::Cell<Option<Arc<OfferCensus>>> = const {
        std::cell::Cell::new(None)
    };
}

/// Desktops, named by their Wayland socket, on which the backend binds
/// wlr-data-control even where the compositor also offers ext.
#[cfg(test)]
static WLR_DESKTOPS: Mutex<Vec<std::path::PathBuf>> = Mutex::new(Vec::new());

/// How many times the backend has bound wlr-data-control in this process.
#[cfg(test)]
pub(crate) static WLR_BINDS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Has every later clipboard operation on `endpoints` bind wlr-data-control.
#[cfg(test)]
pub(crate) fn bind_wlr_on(endpoints: &DesktopEndpoints) {
    let socket = endpoints.wayland_socket().unwrap().to_owned();
    WLR_DESKTOPS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(socket);
}

#[cfg(test)]
#[derive(Default)]
pub(crate) struct OfferCensus {
    pub(crate) announced: std::sync::atomic::AtomicUsize,
    pub(crate) held: std::sync::atomic::AtomicUsize,
}

#[derive(Default)]
struct OfferState {
    #[cfg(test)]
    lose_selection_acknowledgement: bool,
    #[cfg(test)]
    census: Option<Arc<OfferCensus>>,
    #[cfg(test)]
    bind_wlr: bool,
    globals: Vec<GlobalRecord>,
    seats: Vec<SeatRecord>,
    offers: Vec<Offer>,
    selection: Option<ClipboardOffer>,
    selection_generation: u64,
    sync_done: bool,
    publication: Vec<(String, Vec<u8>)>,
    owned_source: Option<ClipboardSource>,
    publication_cancelled: bool,
    selection_lost: Option<Arc<AtomicBool>>,
    readers_dismissed: Arc<AtomicBool>,
    publication_failure: Option<ProtocolError>,
    transferred: Option<Arc<AtomicBool>>,
    paste: Option<Arc<PasteWait>>,
    device_finished: bool,
}

#[derive(Clone)]
struct GlobalRecord {
    name: u32,
    interface: String,
    version: u32,
}

struct SeatRecord {
    proxy: WlSeat,
    name: Option<String>,
}

struct Offer {
    proxy: ClipboardOffer,
    mime_types: Vec<String>,
}

#[derive(Clone)]
enum ClipboardOffer {
    Ext(ExtDataControlOfferV1),
    Wlr(ZwlrDataControlOfferV1),
}

enum ClipboardSource {
    Ext { _proxy: ExtDataControlSourceV1 },
    Wlr { _proxy: ZwlrDataControlSourceV1 },
}

impl ClipboardOffer {
    fn id(&self) -> wayland_client::backend::ObjectId {
        match self {
            Self::Ext(offer) => offer.id(),
            Self::Wlr(offer) => offer.id(),
        }
    }

    fn receive(&self, mime_type: String, descriptor: std::os::fd::BorrowedFd<'_>) {
        match self {
            Self::Ext(offer) => offer.receive(mime_type, descriptor),
            Self::Wlr(offer) => offer.receive(mime_type, descriptor),
        }
    }

    fn destroy(&self) {
        match self {
            Self::Ext(offer) => offer.destroy(),
            Self::Wlr(offer) => offer.destroy(),
        }
    }
}

impl Dispatch<WlRegistry, ()> for OfferState {
    fn event(
        state: &mut Self,
        _proxy: &WlRegistry,
        event: <WlRegistry as Proxy>::Event,
        _data: &(),
        _connection: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => state.globals.push(GlobalRecord {
                name,
                interface,
                version,
            }),
            wl_registry::Event::GlobalRemove { name } => {
                state.globals.retain(|global| global.name != name);
            }
            _ => {}
        }
    }
}

impl Dispatch<WlCallback, ()> for OfferState {
    fn event(
        state: &mut Self,
        _proxy: &WlCallback,
        event: <WlCallback as Proxy>::Event,
        _data: &(),
        _connection: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if matches!(event, wl_callback::Event::Done { .. }) {
            state.sync_done = true;
        }
    }
}

impl Dispatch<WlSeat, ()> for OfferState {
    fn event(
        state: &mut Self,
        proxy: &WlSeat,
        event: <WlSeat as Proxy>::Event,
        _data: &(),
        _connection: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let wayland_client::protocol::wl_seat::Event::Name { name } = event
            && let Some(seat) = state
                .seats
                .iter_mut()
                .find(|seat| seat.proxy.id() == proxy.id())
        {
            seat.name = Some(name);
        }
    }
}

impl Dispatch<ZwlrDataControlManagerV1, ()> for OfferState {
    fn event(
        _state: &mut Self,
        _proxy: &ZwlrDataControlManagerV1,
        _event: <ZwlrDataControlManagerV1 as Proxy>::Event,
        _data: &(),
        _connection: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ExtDataControlManagerV1, ()> for OfferState {
    fn event(
        _state: &mut Self,
        _proxy: &ExtDataControlManagerV1,
        _event: <ExtDataControlManagerV1 as Proxy>::Event,
        _data: &(),
        _connection: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwlrDataControlDeviceV1, ()> for OfferState {
    fn event(
        state: &mut Self,
        proxy: &ZwlrDataControlDeviceV1,
        event: <ZwlrDataControlDeviceV1 as Proxy>::Event,
        _data: &(),
        _connection: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_data_control_device_v1::Event::DataOffer { id } => {
                state.record_data_offer(ClipboardOffer::Wlr(id));
            }
            zwlr_data_control_device_v1::Event::Selection { id } => {
                state.record_selection(id.map(ClipboardOffer::Wlr));
            }
            zwlr_data_control_device_v1::Event::PrimarySelection { id } => {
                state.record_primary_selection(id.map(ClipboardOffer::Wlr));
            }
            zwlr_data_control_device_v1::Event::Finished => {
                proxy.destroy();
                state.device_finished = true;
            }
            _ => {}
        }
    }

    event_created_child!(OfferState, ZwlrDataControlDeviceV1, [
        zwlr_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (ZwlrDataControlOfferV1, ())
    ]);
}

impl Dispatch<ExtDataControlDeviceV1, ()> for OfferState {
    fn event(
        state: &mut Self,
        proxy: &ExtDataControlDeviceV1,
        event: <ExtDataControlDeviceV1 as Proxy>::Event,
        _data: &(),
        _connection: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            ext_data_control_device_v1::Event::DataOffer { id } => {
                state.record_data_offer(ClipboardOffer::Ext(id));
            }
            ext_data_control_device_v1::Event::Selection { id } => {
                state.record_selection(id.map(ClipboardOffer::Ext));
            }
            ext_data_control_device_v1::Event::PrimarySelection { id } => {
                state.record_primary_selection(id.map(ClipboardOffer::Ext));
            }
            ext_data_control_device_v1::Event::Finished => {
                proxy.destroy();
                state.device_finished = true;
            }
            _ => {}
        }
    }

    event_created_child!(OfferState, ExtDataControlDeviceV1, [
        ext_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (ExtDataControlOfferV1, ())
    ]);
}

impl Dispatch<ZwlrDataControlOfferV1, ()> for OfferState {
    fn event(
        state: &mut Self,
        proxy: &ZwlrDataControlOfferV1,
        event: <ZwlrDataControlOfferV1 as Proxy>::Event,
        _data: &(),
        _connection: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let zwlr_data_control_offer_v1::Event::Offer { mime_type } = event {
            state.record_offered_type(&proxy.id(), mime_type);
        }
    }
}

impl Dispatch<ExtDataControlOfferV1, ()> for OfferState {
    fn event(
        state: &mut Self,
        proxy: &ExtDataControlOfferV1,
        event: <ExtDataControlOfferV1 as Proxy>::Event,
        _data: &(),
        _connection: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let ext_data_control_offer_v1::Event::Offer { mime_type } = event {
            state.record_offered_type(&proxy.id(), mime_type);
        }
    }
}

impl Dispatch<ZwlrDataControlSourceV1, ()> for OfferState {
    fn event(
        state: &mut Self,
        proxy: &ZwlrDataControlSourceV1,
        event: <ZwlrDataControlSourceV1 as Proxy>::Event,
        _data: &(),
        _connection: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_data_control_source_v1::Event::Send { mime_type, fd } => {
                state.serve_transfer(&mime_type, fd);
            }
            zwlr_data_control_source_v1::Event::Cancelled => {
                proxy.destroy();
                state.record_lost_selection();
            }
            _ => {}
        }
    }
}

impl Dispatch<ExtDataControlSourceV1, ()> for OfferState {
    fn event(
        state: &mut Self,
        proxy: &ExtDataControlSourceV1,
        event: <ExtDataControlSourceV1 as Proxy>::Event,
        _data: &(),
        _connection: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            ext_data_control_source_v1::Event::Send { mime_type, fd } => {
                state.serve_transfer(&mime_type, fd);
            }
            ext_data_control_source_v1::Event::Cancelled => {
                proxy.destroy();
                state.record_lost_selection();
            }
            _ => {}
        }
    }
}

fn serve_publication(
    representations: &[(String, Vec<u8>)],
    mime_type: &str,
    fd: OwnedFd,
    dismissed: &AtomicBool,
) -> Result<Transfer, ProtocolError> {
    let (_, data) = representations
        .iter()
        .find(|(offered_mime, _)| offered_mime == mime_type)
        .ok_or_else(|| {
            ProtocolError::backend_failure(
                format!("consumer requested unadvertised clipboard MIME type {mime_type:?}"),
                false,
            )
        })?;
    match write_unless_stalled(
        std::fs::File::from(fd),
        data,
        TRANSFER_STALL_LIMIT,
        dismissed,
    ) {
        Ok(true) => Ok(Transfer::Completed),
        // A consumer that stopped reading is treated as one that went away:
        // what it has not taken is never written, and the offer stays valid
        // for others.
        Ok(false) => Ok(Transfer::Abandoned),
        // Closing a per-request transfer descriptor abandons only that consumer's
        // read. The advertised offer and its ownership remain valid.
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::BrokenPipe | ErrorKind::ConnectionReset
            ) =>
        {
            Ok(Transfer::Abandoned)
        }
        Err(error) => Err(ProtocolError::backend_failure(
            format!("serve ordered clipboard representation to consumer: {error}"),
            true,
        )),
    }
}

/// Writes `data` to `destination`, giving up once the reader has taken
/// nothing for `stall_limit`, or once `dismissed` is set and the reader has
/// to be waited for; whether every byte was written.
fn write_unless_stalled(
    mut destination: std::fs::File,
    mut data: &[u8],
    stall_limit: Duration,
    dismissed: &AtomicBool,
) -> std::io::Result<bool> {
    let flags = OFlag::from_bits_truncate(fcntl(&destination, FcntlArg::F_GETFL)?);
    fcntl(&destination, FcntlArg::F_SETFL(flags | OFlag::O_NONBLOCK))?;
    let mut last_taken = Instant::now();
    while !data.is_empty() {
        match destination.write(data) {
            Ok(0) => return Err(ErrorKind::WriteZero.into()),
            Ok(written) => {
                data = &data[written..];
                last_taken = Instant::now();
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                let now = Instant::now();
                let stalled = last_taken + stall_limit;
                if now >= stalled || dismissed.load(Ordering::Acquire) {
                    return Ok(false);
                }
                // The write that follows tells ready from quiet.
                ready_before(
                    destination.as_fd(),
                    PollFlags::POLLOUT,
                    stalled.min(now + DISMISSAL_POLL),
                )?;
            }
            Err(error) => return Err(error),
        }
    }
    Ok(true)
}

fn bounded_roundtrip(
    connection: &Connection,
    queue: &mut EventQueue<OfferState>,
    state: &mut OfferState,
    deadline: Instant,
    operation: &str,
    cancellation: Option<&ExecutionToken>,
) -> Result<(), ProtocolError> {
    state.sync_done = false;
    connection.display().sync(&queue.handle(), ());
    let mut total_dispatched = 0_usize;
    while !state.sync_done {
        require_not_cancelled(cancellation)?;
        require_deadline(deadline, operation)?;
        let dispatched = queue.dispatch_pending(state).map_err(|error| {
            ProtocolError::backend_failure(
                format!("{operation}: dispatch Wayland events: {error}"),
                true,
            )
        })?;
        total_dispatched = total_dispatched.saturating_add(dispatched);
        if total_dispatched > MAX_ROUNDTRIP_EVENTS {
            return Err(ProtocolError::backend_failure(
                format!("{operation} exceeded the bounded Wayland event budget"),
                true,
            ));
        }
        if state.sync_done {
            break;
        }
        queue.flush().map_err(|error| {
            ProtocolError::backend_failure(
                format!("{operation}: flush Wayland requests: {error}"),
                true,
            )
        })?;
        let Some(read_guard) = queue.prepare_read() else {
            if dispatched == 0 {
                thread::sleep(Duration::from_millis(1));
            }
            continue;
        };
        wait_for_readable(
            read_guard.connection_fd(),
            deadline,
            operation,
            cancellation,
        )?;
        read_guard.read().map_err(|error| {
            ProtocolError::backend_failure(
                format!("{operation}: read Wayland events: {error}"),
                true,
            )
        })?;
    }
    Ok(())
}

fn require_not_cancelled(cancellation: Option<&ExecutionToken>) -> Result<(), ProtocolError> {
    if cancellation.is_some_and(ExecutionToken::is_cancelled) {
        return Err(ProtocolError::cancelled("clipboard read was cancelled"));
    }
    Ok(())
}

fn wait_for_readable(
    descriptor: std::os::fd::BorrowedFd<'_>,
    deadline: Instant,
    operation: &str,
    cancellation: Option<&ExecutionToken>,
) -> Result<(), ProtocolError> {
    loop {
        require_not_cancelled(cancellation)?;
        require_deadline(deadline, operation)?;
        if poll_readable(descriptor, wait_end(deadline, cancellation), operation)? {
            return Ok(());
        }
    }
}

fn read_representation(
    mut reader: UnixStream,
    remaining_bytes: usize,
    deadline: Instant,
    cancellation: Option<&ExecutionToken>,
) -> Result<Vec<u8>, ProtocolError> {
    reader.set_nonblocking(true).map_err(|error| {
        ProtocolError::backend_failure(format!("configure clipboard transfer: {error}"), true)
    })?;
    let mut data = Vec::new();
    let mut buffer = [0_u8; 16 * 1024];
    loop {
        let capacity = remaining_bytes.saturating_add(1).saturating_sub(data.len());
        let length = capacity.min(buffer.len());
        if length == 0 {
            return Ok(data);
        }
        require_not_cancelled(cancellation)?;
        require_deadline(deadline, "receive clipboard representation")?;
        let until = wait_end(deadline, cancellation);
        let ready = ready_before(reader.as_fd(), PollFlags::POLLIN, until).map_err(|error| {
            ProtocolError::backend_failure(format!("wait for clipboard transfer: {error}"), true)
        })?;
        let Some(events) = ready else {
            continue;
        };
        if events.intersects(PollFlags::POLLERR | PollFlags::POLLNVAL) {
            return Err(ProtocolError::backend_failure(
                "clipboard transfer became unavailable",
                true,
            ));
        }
        match reader.read(&mut buffer[..length]) {
            Ok(0) => return Ok(data),
            Ok(read) => data.extend_from_slice(&buffer[..read]),
            Err(error) if error.kind() == ErrorKind::WouldBlock => continue,
            Err(error) => {
                return Err(ProtocolError::backend_failure(
                    format!("receive clipboard representation: {error}"),
                    true,
                ));
            }
        }
    }
}

fn bind_seats(registry: &WlRegistry, qh: &QueueHandle<OfferState>, state: &mut OfferState) {
    for global in state
        .globals
        .iter()
        .filter(|global| global.interface == "wl_seat")
    {
        let proxy: WlSeat = registry.bind(global.name, global.version.min(9), qh, ());
        state.seats.push(SeatRecord { proxy, name: None });
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::Write as _,
        os::fd::AsFd as _,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        thread,
        time::{Duration, Instant},
    };

    use super::{
        OfferState, SNAPSHOT_TIMEOUT, Transfer, coordinate_publication, not_offered, offered_type,
        poll_readable, read_representation, serve_publication, wait_for_readable,
    };

    fn types(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    #[test]
    fn a_plain_text_read_takes_the_offer_that_names_utf8() {
        let gtk = types(&["text/plain;charset=utf-8", "UTF8_STRING"]);
        assert_eq!(
            offered_type("text/plain", &gtk),
            Some("text/plain;charset=utf-8")
        );
        assert_eq!(
            offered_type("TEXT/Plain", &types(&["text/plain; Charset=\"UTF8\""])),
            Some("text/plain; Charset=\"UTF8\"")
        );
        // The type itself is taken first where both are offered.
        let both = types(&["text/plain;charset=utf-8", "text/plain"]);
        assert_eq!(offered_type("text/plain", &both), Some("text/plain"));
        assert_eq!(
            offered_type("text/plain;charset=utf-8", &both),
            Some("text/plain;charset=utf-8")
        );
        // Any text type asked for bare is answered the same way.
        assert_eq!(
            offered_type("text/html", &types(&["text/html;charset=utf-8"])),
            Some("text/html;charset=utf-8")
        );
        assert_eq!(
            offered_type("text/csv", &types(&["text/csv; charset=UTF-8"])),
            Some("text/csv; charset=UTF-8")
        );
    }

    #[test]
    fn no_other_offer_stands_in_for_the_type_asked_for() {
        for (requested, offered) in [
            // Bytes in another charset are not what the bare type means.
            ("text/plain", "text/plain;charset=iso-8859-1"),
            ("text/plain", "text/plain;charset=utf-8;format=flowed"),
            // Only a charset parameter names the encoding.
            ("text/plain", "text/plain;format=utf-8"),
            ("text/plain", "text/html;charset=utf-8"),
            ("text/plain", "UTF8_STRING"),
            // A request that names a charset is answered by that type only.
            ("text/plain;charset=utf-8", "text/plain"),
            ("text/plain;charset=us-ascii", "text/plain;charset=utf-8"),
            ("image/png", "image/png;charset=utf-8"),
            ("é", "é;charset=utf-8"),
        ] {
            assert_eq!(
                offered_type(requested, &types(&[offered])),
                None,
                "{requested} from {offered}"
            );
        }
    }

    #[test]
    fn a_refused_read_names_the_types_on_offer_within_bounds() {
        let error = not_offered(
            "text/html",
            &types(&["text/plain;charset=utf-8", "UTF8_STRING"]),
        );
        assert_eq!(
            error.message,
            r#"the clipboard does not offer "text/html"; it offers "text/plain;charset=utf-8", "UTF8_STRING""#
        );
        assert!(error.retryable);

        // Sixteen names are given and the rest counted; a name is cut at
        // 96 bytes, on a character boundary, and marked as cut.
        let long = format!("line\nbreak/{}", "é".repeat(60));
        let many: Vec<String> = std::iter::once(long.clone())
            .chain((1..20).map(|index| format!("x/{index}")))
            .collect();
        let message = not_offered("text/plain", &many).message;
        let cut = &long[..95];
        assert!(message.contains(&format!("{cut:?}…, ")), "{message}");
        assert!(message.ends_with(r#", "x/15" and 4 more"#), "{message}");
        assert!(!message.contains('\n'), "{message}");
    }

    struct FakeOwnership(Arc<AtomicBool>);

    impl Drop for FakeOwnership {
        fn drop(&mut self) {
            self.0.store(false, Ordering::Release);
        }
    }

    #[test]
    fn stop_interrupts_an_unanswered_ownership_probe() {
        let cancellation = &waldo_controller::test_batch::token();
        let (probe, probes) = super::channel();
        let publication = super::Publication {
            failure: Arc::default(),
            transferred: Arc::default(),
            scope: Some(Arc::default()),
            selection_lost: Arc::default(),
            probe: Some(probe),
            worker_ended: Arc::default(),
            readers_dismissed: Arc::default(),
            paste: None,
        };
        thread::scope(|scope| {
            let (finished, result) = super::sync_channel(1);
            scope.spawn(move || {
                finished
                    .send(publication.confirm_temporary(cancellation))
                    .unwrap();
            });
            let waiting = probes.recv_timeout(Duration::from_secs(30)).unwrap();
            cancellation.cancel();
            assert!(waiting.cancellation.as_ref().unwrap().is_cancelled());
            let failure = result
                .recv_timeout(Duration::from_secs(30))
                .unwrap()
                .unwrap_err();
            assert_eq!(failure.code, waldo_protocol::ErrorCode::Cancelled);
        });
    }

    #[test]
    fn timeout_waits_until_a_late_worker_can_no_longer_retain_ownership() {
        let claimed = Arc::new(AtomicBool::new(false));
        let owned = Arc::new(AtomicBool::new(false));
        let served = Arc::new(AtomicBool::new(false));
        let prepare_claimed = Arc::clone(&claimed);
        let prepare_owned = Arc::clone(&owned);
        let serve_called = Arc::clone(&served);

        let error = coordinate_publication(
            Duration::from_millis(20),
            move |deadline| {
                thread::sleep(
                    deadline.saturating_duration_since(Instant::now()) + Duration::from_millis(20),
                );
                prepare_claimed.store(true, Ordering::Release);
                prepare_owned.store(true, Ordering::Release);
                Ok(Some(FakeOwnership(prepare_owned)))
            },
            move |_ownership| serve_called.store(true, Ordering::Release),
        )
        .unwrap_err();

        assert!(
            error
                .message
                .contains("acknowledge ordered clipboard publication")
        );
        assert!(claimed.load(Ordering::Acquire));
        assert!(!owned.load(Ordering::Acquire));
        assert!(!served.load(Ordering::Acquire));
    }

    #[test]
    fn consumer_disconnect_does_not_invalidate_the_published_offer() {
        let (reader, writer) = std::os::unix::net::UnixStream::pair().unwrap();
        drop(reader);

        let transfer = serve_publication(
            &[("text/plain".into(), b"payload".to_vec())],
            "text/plain",
            writer.into(),
            &AtomicBool::new(false),
        )
        .unwrap();

        // The offer survives, but the abandoned read transferred nothing.
        assert_eq!(transfer, Transfer::Abandoned);
    }

    #[test]
    fn a_consumer_that_stops_reading_is_abandoned_at_the_stall_limit() {
        let (reader, writer) = std::os::unix::net::UnixStream::pair().unwrap();
        // Far more than the socket buffers hold, so the writer must wait on
        // a reader that never reads.
        let payload = vec![b'a'; 16 * 1024 * 1024];
        let started = Instant::now();

        let transfer = serve_publication(
            &[("text/plain".into(), payload)],
            "text/plain",
            writer.into(),
            &AtomicBool::new(false),
        )
        .unwrap();

        assert_eq!(transfer, Transfer::Abandoned);
        let waited = started.elapsed();
        assert!(waited >= super::TRANSFER_STALL_LIMIT, "{waited:?}");
        drop(reader);
    }

    /// Dismissing the readers ends the wait for one that has stopped, and
    /// for each that asks afterwards, and a reader that need not be waited
    /// for still gets all it asked for. The stall limit here is far longer
    /// than the test waits, so only the dismissal can end a transfer.
    #[test]
    fn dismissed_readers_are_not_waited_for() {
        const NEVER_STALLED: Duration = Duration::from_secs(600);
        let large = vec![b'a'; 16 * 1024 * 1024];
        let dismissed = AtomicBool::new(false);
        let write = |writer: std::os::unix::net::UnixStream, data: &[u8]| {
            super::write_unless_stalled(
                std::fs::File::from(std::os::fd::OwnedFd::from(writer)),
                data,
                NEVER_STALLED,
                &dismissed,
            )
            .unwrap()
        };
        let (mut stopped, writer) = std::os::unix::net::UnixStream::pair().unwrap();
        thread::scope(|scope| {
            let (finished, transfer) = super::sync_channel(1);
            let (write, large) = (&write, &large);
            scope.spawn(move || finished.send(write(writer, large)));
            // Bytes to read show the transfer has begun; the rest of the
            // offer is more than the socket holds.
            std::io::Read::read_exact(&mut stopped, &mut [0]).unwrap();
            assert!(transfer.try_recv().is_err());
            dismissed.store(true, Ordering::Release);
            let whole = transfer.recv_timeout(Duration::from_secs(30));
            // A transfer still waiting ends with its reader, so that a
            // failure here is reported and does not hang.
            if whole.is_err() {
                stopped.shutdown(std::net::Shutdown::Both).unwrap();
            }
            assert_eq!(whole, Ok(false));
        });

        let (reader, writer) = std::os::unix::net::UnixStream::pair().unwrap();
        assert!(!write(writer, &large));
        drop(reader);

        let (mut reader, writer) = std::os::unix::net::UnixStream::pair().unwrap();
        assert!(write(writer, b"short"));
        let mut received = Vec::new();
        std::io::Read::read_to_end(&mut reader, &mut received).unwrap();
        assert_eq!(received, b"short");
    }

    /// The stall limit runs from the last bytes the consumer took, so one
    /// that is slow overall and keeps taking gets the whole offer.
    #[test]
    fn a_slow_consumer_is_waited_for_past_the_stall_limit() {
        const LIMIT: Duration = Duration::from_secs(1);
        let (mut reader, writer) = std::os::unix::net::UnixStream::pair().unwrap();
        // Each byte says where in the offer it belongs, so a part written
        // twice or out of place shows.
        let payload: Vec<u8> = (0..4 * 1024 * 1024_u32)
            .map(|index| (index % 251) as u8)
            .collect();
        let expected = payload.clone();
        let consumer = thread::spawn(move || {
            let mut received = Vec::new();
            let mut part = vec![0; 128 * 1024];
            loop {
                match std::io::Read::read(&mut reader, &mut part).unwrap() {
                    0 => return received,
                    read => received.extend_from_slice(&part[..read]),
                }
                // Sixteen pauses or more, together longer than the limit and
                // each far shorter, so a busy machine can add to one.
                if received.len() < 2 * 1024 * 1024 {
                    thread::sleep(LIMIT / 10);
                }
            }
        });

        let started = Instant::now();
        let whole = super::write_unless_stalled(
            std::fs::File::from(std::os::fd::OwnedFd::from(writer)),
            &payload,
            LIMIT,
            &AtomicBool::new(false),
        )
        .unwrap();
        let waited = started.elapsed();

        assert!(whole);
        assert!(waited > LIMIT, "{waited:?}");
        assert!(
            consumer.join().unwrap() == expected,
            "the offer arrived changed"
        );
    }

    #[test]
    fn a_consumer_that_keeps_reading_receives_the_whole_offer() {
        let (mut reader, writer) = std::os::unix::net::UnixStream::pair().unwrap();
        let payload = vec![b'b'; 4 * 1024 * 1024];
        let expected = payload.len();
        let consumer = thread::spawn(move || {
            let mut received = Vec::new();
            std::io::Read::read_to_end(&mut reader, &mut received).unwrap();
            received.len()
        });

        let transfer = serve_publication(
            &[("text/plain".into(), payload)],
            "text/plain",
            writer.into(),
            &AtomicBool::new(false),
        )
        .unwrap();

        assert_eq!(transfer, Transfer::Completed);
        assert_eq!(consumer.join().unwrap(), expected);
    }

    #[test]
    fn completed_transfers_leave_the_publication_available() {
        let transferred = Arc::new(AtomicBool::new(false));
        let state = OfferState {
            transferred: Some(Arc::clone(&transferred)),
            ..OfferState::default()
        };

        assert!(!transferred.load(Ordering::Acquire));
        state.record_completed_transfer();
        assert!(transferred.load(Ordering::Acquire));
        assert!(!state.publication_cancelled);
    }

    #[test]
    fn genuine_consumer_write_failure_is_payload_free_and_observable() {
        let destination = std::fs::OpenOptions::new()
            .write(true)
            .open("/dev/full")
            .unwrap();

        let error = serve_publication(
            &[("text/plain".into(), b"private-value".to_vec())],
            "text/plain",
            destination.into(),
            &AtomicBool::new(false),
        )
        .unwrap_err();

        assert!(
            error
                .message
                .contains("serve ordered clipboard representation")
        );
        assert!(!error.message.contains("private-value"));
    }

    #[test]
    fn publication_readiness_waits_when_idle_and_fails_closed_on_hangup() {
        let (reader, mut writer) = std::os::unix::net::UnixStream::pair().unwrap();
        let within = |time| poll_readable(reader.as_fd(), Instant::now() + time, "test");
        let started = Instant::now();
        assert!(!within(Duration::from_millis(20)).unwrap());
        assert!(started.elapsed() >= Duration::from_millis(20));

        writer.write_all(b"x").unwrap();
        assert!(within(Duration::from_secs(1)).unwrap());

        drop(writer);
        let error = within(Duration::from_secs(1)).unwrap_err();
        assert!(error.message.contains("became unavailable"));
    }

    #[test]
    fn hangup_readiness_fails_immediately_instead_of_spinning() {
        let (reader, writer) = std::os::unix::net::UnixStream::pair().unwrap();
        drop(writer);
        let error = wait_for_readable(
            reader.as_fd(),
            Instant::now() + Duration::from_secs(1),
            "test Wayland roundtrip",
            None,
        )
        .unwrap_err();

        // Spinning would last until the deadline and report that instead.
        assert!(error.message.contains("became unavailable"));
    }

    #[test]
    fn a_stream_that_never_finishes_is_bounded_by_the_snapshot_deadline() {
        let (reader, mut writer) = std::os::unix::net::UnixStream::pair().unwrap();
        let writer = thread::spawn(move || {
            let block = [b'x'; 4096];
            while writer.write_all(&block).is_ok() {
                thread::sleep(std::time::Duration::from_millis(1));
            }
        });
        let error = read_representation(
            reader,
            usize::MAX,
            Instant::now() + std::time::Duration::from_millis(40),
            None,
        )
        .unwrap_err();

        assert!(error.message.contains("snapshot limit"));
        writer.join().unwrap();
    }

    /// The deadline here is far longer than the test waits, so only the Stop
    /// can end a transfer whose owner sends nothing.
    #[test]
    fn a_stop_ends_the_wait_for_an_owner_that_sends_nothing() {
        let cancellation = waldo_controller::test_batch::token();
        let (reader, owner) = std::os::unix::net::UnixStream::pair().unwrap();
        thread::scope(|scope| {
            let (finished, transfer) = super::sync_channel(1);
            let token = &cancellation;
            scope.spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(600);
                finished.send(read_representation(reader, 16, deadline, Some(token)))
            });
            // Long enough for the read to be waiting, and to find it still
            // waiting after several looks for a Stop.
            assert!(transfer.recv_timeout(super::STOP_POLL * 4).is_err());
            cancellation.cancel();
            let stopped = transfer.recv_timeout(Duration::from_secs(30));
            // A read still waiting ends with its owner, so that a failure
            // here is reported and does not hang.
            drop(owner);
            assert_eq!(
                stopped.unwrap().unwrap_err().code,
                waldo_protocol::ErrorCode::Cancelled
            );
        });
    }

    /// Changes the primary selection `times` times from a client of its
    /// own, each time to a new source, and returns once the compositor has
    /// answered every change.
    fn change_primary_selection(seat: &super::Seat, times: usize) {
        use wayland_protocols_wlr::data_control::v1::client::zwlr_data_control_manager_v1::ZwlrDataControlManagerV1;

        let deadline = Instant::now() + SNAPSHOT_TIMEOUT;
        let mut discovered =
            super::discover(&seat.endpoints, OfferState::default(), deadline, "", None).unwrap();
        let qh = discovered.queue.handle();
        let wl_seat = discovered.seat(&seat.name).unwrap();
        let global = discovered
            .state
            .globals
            .iter()
            .find(|global| global.interface == "zwlr_data_control_manager_v1")
            .cloned()
            .expect("the compositor offers wlr-data-control");
        assert!(global.version >= 2, "primary selection needs wlr version 2");
        let manager: ZwlrDataControlManagerV1 = discovered.registry.bind(global.name, 2, &qh, ());
        let device = manager.get_data_device(&wl_seat, &qh, ());
        let mut sources = Vec::with_capacity(times);
        for _ in 0..times {
            let source = manager.create_data_source(&qh, ());
            source.offer("text/plain;charset=utf-8".to_owned());
            device.set_primary_selection(Some(&source));
            sources.push(source);
        }
        discovered
            .roundtrip(deadline, "change the primary selection", None)
            .unwrap();
        device.set_primary_selection(None);
        discovered
            .roundtrip(deadline, "empty the primary selection", None)
            .unwrap();
    }

    /// Readers that asked for the pasted text and then stopped reading would
    /// each hold the paste's worker for the stall limit, and there are enough
    /// of them here to outlast the restoration's own deadline.
    #[test]
    #[ignore = "requires Niri, Xvfb, AT-SPI and a systemd user manager"]
    fn stalled_readers_do_not_cost_a_stop_the_clipboard_it_restores() {
        use waldo_action::ActionExecutor as _;
        use waldo_private_desktop::{DesktopSpec, PrivateDesktop};

        const READERS: usize = 7;
        let root = crate::desktop_directory::DesktopDirectory::new();
        let desktop =
            PrivateDesktop::start(&DesktopSpec::in_directory(root.desktop_path())).unwrap();
        let executor = crate::ClipboardExecutor::initialise(desktop.endpoints()).unwrap();
        let earlier = vec![("text/plain".to_owned(), b"before the paste".to_vec())];
        let _earlier_owner = super::publish(&executor.seat, earlier.clone()).unwrap();
        let cancellation = &waldo_controller::test_batch::token();
        let mut paste = executor.snapshot_for_paste(cancellation).unwrap();
        executor
            .offer_paste_text(&"a".repeat(2 * 1024 * 1024), None, &mut paste, cancellation)
            .unwrap();

        let (client, _device) = super::open_device(
            &executor.seat,
            Instant::now() + SNAPSHOT_TIMEOUT,
            "ask for the pasted text",
            None,
        )
        .unwrap();
        let offer = client.state.selection.clone().unwrap();
        let mut readers: Vec<_> = (0..READERS)
            .map(|_| {
                let (reader, writer) = std::os::unix::net::UnixStream::pair().unwrap();
                offer.receive("text/plain".into(), writer.as_fd());
                client.connection.flush().unwrap();
                reader
            })
            .collect();
        // The first byte shows the worker has begun on the readers.
        readers[0].set_read_timeout(Some(SNAPSHOT_TIMEOUT)).unwrap();
        std::io::Read::read_exact(&mut readers[0], &mut [0]).unwrap();

        cancellation.cancel();
        executor.restore_paste(paste, cancellation).unwrap_err();
        // Waiting for the readers would have used up the restoration's time.
        assert_eq!(executor.release_all(), None);
        assert_eq!(
            super::snapshot(&executor.seat, crate::MAX_CLIPBOARD_BYTES).unwrap(),
            earlier
        );
        drop(readers);
        assert_eq!(desktop.end(), None);
    }

    #[test]
    #[ignore = "requires Niri, Xvfb, AT-SPI and a systemd user manager"]
    fn a_publication_holds_no_offer_for_each_change_of_the_primary_selection() {
        use std::sync::atomic::Ordering::Acquire;
        use waldo_private_desktop::{DesktopSpec, PrivateDesktop};

        const CHANGES: usize = 200;
        let root = crate::desktop_directory::DesktopDirectory::new();
        let desktop =
            PrivateDesktop::start(&DesktopSpec::in_directory(root.desktop_path())).unwrap();
        let seat = super::probe(desktop.endpoints()).unwrap();
        let census = Arc::new(super::OfferCensus::default());
        super::OFFER_CENSUS.set(Some(Arc::clone(&census)));
        let publication = super::publish(
            &seat,
            vec![("text/plain;charset=utf-8".into(), b"held".to_vec())],
        )
        .unwrap();
        let held_once_published = census.held.load(Acquire);
        let announced_once_published = census.announced.load(Acquire);

        change_primary_selection(&seat, CHANGES);
        // The worker records each offer before the event that says what it
        // is for, so the count is read once every change has been told.
        let deadline = Instant::now() + Duration::from_secs(30);
        while (census.announced.load(Acquire) < announced_once_published + CHANGES
            || census.held.load(Acquire) != held_once_published)
            && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(10));
        }

        assert!(
            census.announced.load(Acquire) >= announced_once_published + CHANGES,
            "the publication was told of {} offers after {CHANGES} changes",
            census.announced.load(Acquire) - announced_once_published
        );
        assert_eq!(census.held.load(Acquire), held_once_published);
        assert!(publication.failure().is_none());
        assert_eq!(desktop.end(), None);
    }
}
