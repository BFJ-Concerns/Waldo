//! Length-delimited JSON transport for Waldo's private controller socket.

use std::{
    collections::HashMap,
    error::Error,
    fmt, io,
    path::{Path, PathBuf},
    time::Duration,
};

use serde::{Serialize, de::DeserializeOwned};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::UnixStream,
    sync::{Mutex, mpsc, oneshot, watch},
};
use waldo_protocol::{
    ClientId, ClientMessage, ConnectionId, DesktopId, RequestId, SCHEMA_MAJOR_VERSION,
    ServerMessage,
};
use waldo_settings::{Settings, SettingsError};

/// Maximum accepted JSON payload, excluding the four-byte length prefix.
///
/// This covers a worst-case base64-encoded 3840×2160 RGBA observation while
/// retaining a firm allocation bound for malformed local clients.
pub const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug)]
pub enum TransportError {
    Io(io::Error),
    Json(serde_json::Error),
    FrameTooLarge {
        size: usize,
        maximum: usize,
    },
    ConnectionClosed,
    /// EOF after at least one byte of the four-byte frame prefix.
    TruncatedFrame,
    /// The request may have executed, but its response was lost.
    OutcomeUnknown {
        reason: String,
    },
    Handshake(String),
    /// A request was not dispatched on a failed connection.
    ConnectionFailed(String),
    /// A request was not dispatched because another request with its id is
    /// still awaiting a response. Only that request is refused: the
    /// connection, and every request already sent on it, carries on.
    DuplicateRequestId(RequestId),
    ResponseMismatch {
        expected: RequestId,
        received: Option<RequestId>,
    },
    Settings(SettingsError),
}

impl fmt::Display for TransportError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "controller socket I/O failed: {error}"),
            Self::Json(error) => match error.classify() {
                serde_json::error::Category::Data => write!(
                    formatter,
                    "controller message does not match the protocol schema: {error}"
                ),
                _ => write!(formatter, "controller message is invalid JSON: {error}"),
            },
            Self::FrameTooLarge { size, maximum } => {
                write!(
                    formatter,
                    "controller frame is {size} bytes; maximum is {maximum}"
                )
            }
            Self::ConnectionClosed => formatter.write_str("controller socket closed"),
            Self::TruncatedFrame => {
                formatter.write_str("controller frame length prefix was truncated")
            }
            Self::OutcomeUnknown { reason } => write!(
                formatter,
                "the controller connection failed after the request was sent: {reason}"
            ),
            Self::Handshake(message) => write!(formatter, "controller handshake failed: {message}"),
            Self::ConnectionFailed(message) => {
                write!(formatter, "controller connection failed: {message}")
            }
            Self::DuplicateRequestId(request_id) => write!(
                formatter,
                "request id {} is already awaiting a response on this connection",
                request_id.get()
            ),
            Self::ResponseMismatch { expected, received } => write!(
                formatter,
                "controller response id {received:?} does not match request {}",
                expected.get()
            ),
            Self::Settings(error) => write!(formatter, "controller socket settings: {error}"),
        }
    }
}

/// Returns the controller socket the operator's settings name.
pub fn default_socket_path() -> Result<PathBuf, TransportError> {
    Ok(Settings::load()?.socket_path()?)
}

impl From<SettingsError> for TransportError {
    fn from(error: SettingsError) -> Self {
        Self::Settings(error)
    }
}

impl Error for TransportError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Json(error) => Some(error),
            Self::Settings(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for TransportError {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}

impl From<serde_json::Error> for TransportError {
    fn from(value: serde_json::Error) -> Self {
        Self::Json(value)
    }
}

/// Writes one bounded, length-delimited JSON value.
pub async fn write_message<W, T>(writer: &mut W, message: &T) -> Result<(), TransportError>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    write_message_with_progress(writer, message, &mut false).await
}

/// Writes one frame, setting `frame_complete` once every byte of it has been
/// written, so a caller that abandons the write part-way knows whether the
/// peer could decode it.
async fn write_message_with_progress<W, T>(
    writer: &mut W,
    message: &T,
    frame_complete: &mut bool,
) -> Result<(), TransportError>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let payload = serde_json::to_vec(message)?;
    if payload.len() > MAX_FRAME_BYTES {
        return Err(TransportError::FrameTooLarge {
            size: payload.len(),
            maximum: MAX_FRAME_BYTES,
        });
    }
    writer.write_u32(payload.len() as u32).await?;
    writer.write_all(&payload).await?;
    *frame_complete = true;
    writer.flush().await?;
    Ok(())
}

/// Reads one bounded, length-delimited JSON value.
pub async fn read_message<R, T>(reader: &mut R) -> Result<T, TransportError>
where
    R: AsyncRead + Unpin,
    T: DeserializeOwned,
{
    let payload = read_frame(reader).await?;
    Ok(serde_json::from_slice(&payload)?)
}

/// Reads one bounded frame without interpreting its JSON payload.
///
/// The controller service uses this lower-level boundary so a recoverably
/// framed request which does not match the current schema can receive a
/// structured protocol error without closing the healthy connection.
pub async fn read_frame<R>(reader: &mut R) -> Result<Vec<u8>, TransportError>
where
    R: AsyncRead + Unpin,
{
    let mut prefix = [0; 4];
    if reader.read(&mut prefix[..1]).await? == 0 {
        return Err(TransportError::ConnectionClosed);
    }
    match reader.read_exact(&mut prefix[1..]).await {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => {
            return Err(TransportError::TruncatedFrame);
        }
        Err(error) => return Err(TransportError::Io(error)),
    }
    let size = u32::from_be_bytes(prefix) as usize;
    if size > MAX_FRAME_BYTES {
        return Err(TransportError::FrameTooLarge {
            size,
            maximum: MAX_FRAME_BYTES,
        });
    }

    let mut payload = vec![0; size];
    reader.read_exact(&mut payload).await?;
    Ok(payload)
}

/// A connected and schema-checked controller client.
pub struct ControllerClient {
    stream: UnixStream,
    connection_id: ConnectionId,
    live_desktop: Option<DesktopId>,
}

type ResponseSender = oneshot::Sender<Result<ServerMessage, TransportError>>;

struct PendingRequest {
    message: ClientMessage,
    response: ResponseSender,
}

/// What both pipelined workers share: the callers awaiting a response, the
/// request being written, and the failure that ended the connection, once
/// one has.
#[derive(Default)]
struct ConnectionState {
    pending: HashMap<RequestId, ResponseSender>,
    /// The request whose frame the writer is writing now. A failure leaves
    /// it to the writer, which alone knows whether its frame was finished.
    writing: Option<RequestId>,
    failure: Option<String>,
    /// Becomes true when `failure` is first recorded, which tells the writer
    /// to abandon a frame it has not finished.
    failed: watch::Sender<bool>,
}

type SharedConnection = std::sync::Arc<Mutex<ConnectionState>>;

impl ConnectionState {
    /// Records the failure that ends the connection. Every request already
    /// written is answered with an unknown outcome, since a failure cannot
    /// prove the controller did not act on it; the one being written is
    /// answered by the writer.
    fn fail(&mut self, reason: String) {
        let reason = self.failure.get_or_insert(reason).clone();
        self.failed.send_replace(true);
        let writing = self
            .writing
            .and_then(|request_id| Some((request_id, self.pending.remove(&request_id)?)));
        for (_, sender) in self.pending.drain() {
            let _ = sender.send(Err(TransportError::OutcomeUnknown {
                reason: reason.clone(),
            }));
        }
        if let Some((request_id, sender)) = writing {
            self.pending.insert(request_id, sender);
        }
    }
}

/// A cloneable controller connection which safely pipelines requests.
///
/// This is required by bindings whose Stop request must be able to overtake a
/// long-running Act request on the same lease-owning connection. Once the
/// connection fails, it sends nothing more: a request whose frame was not
/// yet written, and every later one, fails with that reason as unsent.
#[derive(Clone)]
pub struct PipelinedControllerClient {
    requests: mpsc::Sender<PendingRequest>,
    connection: SharedConnection,
    failed: watch::Receiver<bool>,
    live_desktop: Option<DesktopId>,
}

impl PipelinedControllerClient {
    pub async fn connect(path: &Path, client_id: ClientId) -> Result<Self, TransportError> {
        let ControllerClient {
            stream,
            live_desktop,
            ..
        } = ControllerClient::connect(path, client_id).await?;
        let (reader, writer) = stream.into_split();
        let connection = SharedConnection::default();
        let failed = connection.lock().await.failed.subscribe();
        let (request_tx, request_rx) = mpsc::channel(16);

        tokio::spawn(write_requests(writer, request_rx, connection.clone()));
        tokio::spawn(read_responses(reader, connection.clone()));

        Ok(Self {
            requests: request_tx,
            connection,
            failed,
            live_desktop,
        })
    }

    /// Whether `desktop` is the live one. A controller that does not say
    /// which is leaves every desktop to be taken for it.
    pub fn is_live(&self, desktop: DesktopId) -> bool {
        self.live_desktop.is_none_or(|live| live == desktop)
    }

    /// Whether the connection has failed, after which it sends nothing and
    /// a binding wanting the controller needs a new connection.
    pub fn has_failed(&self) -> bool {
        *self.failed.borrow()
    }

    pub async fn request(&self, message: ClientMessage) -> Result<ServerMessage, TransportError> {
        self.send(message).await.response().await
    }

    /// Queues a request and returns once it is queued, before it is
    /// answered. Requests reach the controller in the order they were
    /// queued, so a caller that queues one request after another has
    /// returned knows the controller reads them in that order.
    pub async fn send(&self, message: ClientMessage) -> PendingResponse {
        if self.has_failed() {
            return PendingResponse {
                client: self.clone(),
                response: None,
            };
        }
        let (response_tx, response_rx) = oneshot::channel();
        let queued = self
            .requests
            .send(PendingRequest {
                message,
                response: response_tx,
            })
            .await
            .is_ok();
        PendingResponse {
            client: self.clone(),
            response: queued.then_some(response_rx),
        }
    }

    async fn recorded_failure(&self) -> TransportError {
        match &self.connection.lock().await.failure {
            Some(reason) => TransportError::ConnectionFailed(reason.clone()),
            None => TransportError::ConnectionClosed,
        }
    }
}

/// The answer to a request [`PipelinedControllerClient::send`] queued.
pub struct PendingResponse {
    client: PipelinedControllerClient,
    /// `None` where the connection had closed before the request was queued.
    response: Option<oneshot::Receiver<Result<ServerMessage, TransportError>>>,
}

impl PendingResponse {
    /// Waits for the controller's response.
    pub async fn response(self) -> Result<ServerMessage, TransportError> {
        match self.response {
            Some(response) => match response.await {
                Ok(response) => response,
                Err(_) => Err(self.client.recorded_failure().await),
            },
            None => Err(self.client.recorded_failure().await),
        }
    }
}

async fn write_requests<W: AsyncWrite + Unpin>(
    mut writer: W,
    mut requests: mpsc::Receiver<PendingRequest>,
    connection: SharedConnection,
) {
    let mut failed = connection.lock().await.failed.subscribe();
    loop {
        let request = tokio::select! {
            biased;
            _ = failed.wait_for(|failed| *failed) => break,
            request = requests.recv() => match request {
                Some(request) => request,
                None => break,
            },
        };
        let request_id = request.message.request_id();
        {
            let mut state = connection.lock().await;
            if let Some(reason) = &state.failure {
                let reason = TransportError::ConnectionFailed(reason.clone());
                let _ = request.response.send(Err(reason));
                break;
            }
            match state.pending.entry(request_id) {
                std::collections::hash_map::Entry::Occupied(_) => {
                    let _ = request
                        .response
                        .send(Err(TransportError::DuplicateRequestId(request_id)));
                    continue;
                }
                std::collections::hash_map::Entry::Vacant(slot) => {
                    slot.insert(request.response);
                }
            }
            state.writing = Some(request_id);
        }
        // A failure while the frame is unfinished abandons it: the
        // controller never acts on a frame it cannot decode, so the request
        // is answered as unsent rather than written late.
        let mut frame_complete = false;
        let written = tokio::select! {
            biased;
            _ = failed.wait_for(|failed| *failed) => None,
            written = write_message_with_progress(&mut writer, &request.message, &mut frame_complete) => Some(written),
        };
        let mut state = connection.lock().await;
        state.writing = None;
        // A frame finished just as the connection failed is answered here
        // too, since the failure left it to the writer.
        let failure = match written {
            Some(Err(error)) => Some(error.to_string()),
            Some(Ok(())) | None => state.failure.clone(),
        };
        let Some(reason) = failure else {
            continue;
        };
        if let Some(sender) = state.pending.remove(&request_id) {
            let _ = sender.send(Err(if frame_complete {
                TransportError::OutcomeUnknown {
                    reason: reason.clone(),
                }
            } else {
                TransportError::ConnectionFailed(reason.clone())
            }));
        }
        state.fail(reason);
        break;
    }

    // Drop the write half even while callers keep their handles. The
    // controller sees EOF and can release the connection's driving lease.
    drop(writer);
    requests.close();
    let reason = {
        let mut state = connection.lock().await;
        state.fail("controller request channel closed".into());
        state.failure.clone().expect("the connection has failed")
    };
    while let Some(request) = requests.recv().await {
        let _ = request
            .response
            .send(Err(TransportError::ConnectionFailed(reason.clone())));
    }
}

async fn read_responses(mut reader: tokio::net::unix::OwnedReadHalf, connection: SharedConnection) {
    let mut failed = connection.lock().await.failed.subscribe();
    loop {
        let read = tokio::select! {
            biased;
            _ = failed.wait_for(|failed| *failed) => return,
            read = read_message::<_, ServerMessage>(&mut reader) => read,
        };
        let response = match read {
            Ok(response) => response,
            Err(error) => {
                connection.lock().await.fail(error.to_string());
                return;
            }
        };
        let mut state = connection.lock().await;
        let sender = response
            .request_id()
            .and_then(|request_id| state.pending.remove(&request_id));
        match sender {
            Some(sender) => {
                let _ = sender.send(Ok(response));
            }
            None => {
                // A response nobody awaits means the two ends no longer agree
                // on the conversation, so nothing later can be trusted.
                let reason = match response {
                    ServerMessage::Error { error, .. } => {
                        format!("controller reported a connection error: {}", error.message)
                    }
                    other => format!(
                        "controller answered request id {:?}, which no request is awaiting",
                        other.request_id().map(RequestId::get)
                    ),
                };
                state.fail(reason);
                return;
            }
        }
    }
}

// A cold controller reports private desktop readiness in Connected. Allow
// time for its scope, session bus and accessibility checks to finish.
const HELLO_TIMEOUT: Duration = Duration::from_secs(45);

impl ControllerClient {
    pub async fn connect(path: &Path, client_id: ClientId) -> Result<Self, TransportError> {
        tokio::time::timeout(HELLO_TIMEOUT, Self::handshake(path, client_id))
            .await
            .map_err(|_| TransportError::Handshake("controller Hello deadline elapsed".into()))?
    }

    async fn handshake(path: &Path, client_id: ClientId) -> Result<Self, TransportError> {
        let mut stream = UnixStream::connect(path).await?;
        let request_id = RequestId::new(1);
        write_message(
            &mut stream,
            &ClientMessage::Hello {
                request_id,
                schema_major: SCHEMA_MAJOR_VERSION,
                client_id,
            },
        )
        .await?;

        match read_message(&mut stream).await? {
            ServerMessage::Connected {
                request_id: received,
                connection_id,
                live_desktop,
                ..
            } if received == request_id => Ok(Self {
                stream,
                connection_id,
                live_desktop,
            }),
            ServerMessage::Error { error, .. } => Err(TransportError::Handshake(error.message)),
            other => Err(TransportError::Handshake(format!(
                "unexpected response: {other:?}"
            ))),
        }
    }

    pub const fn connection_id(&self) -> ConnectionId {
        self.connection_id
    }

    pub async fn request(
        &mut self,
        message: &ClientMessage,
    ) -> Result<ServerMessage, TransportError> {
        let expected = message.request_id();
        write_message(&mut self.stream, message).await?;
        let response: ServerMessage = read_message(&mut self.stream).await?;
        if response.request_id() != Some(expected) {
            return Err(TransportError::ResponseMismatch {
                expected,
                received: response.request_id(),
            });
        }
        Ok(response)
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncWriteExt, duplex};

    use super::{MAX_FRAME_BYTES, TransportError, read_frame, read_message, write_message};

    #[tokio::test]
    async fn messages_round_trip_over_an_async_stream() {
        let (mut writer, mut reader) = duplex(128);
        write_message(&mut writer, &vec!["observe", "act"])
            .await
            .unwrap();

        let decoded: Vec<String> = read_message(&mut reader).await.unwrap();

        assert_eq!(decoded, ["observe", "act"]);
    }

    #[tokio::test]
    async fn raw_frame_reading_preserves_recoverable_invalid_json() {
        let (mut writer, mut reader) = duplex(128);
        writer.write_u32(9).await.unwrap();
        writer.write_all(b"{not-json").await.unwrap();

        assert_eq!(read_frame(&mut reader).await.unwrap(), b"{not-json");
    }

    #[tokio::test]
    async fn oversized_incoming_frames_are_rejected_before_allocation() {
        let (mut writer, mut reader) = duplex(16);
        writer
            .write_u32((MAX_FRAME_BYTES + 1) as u32)
            .await
            .unwrap();

        let error = read_message::<_, serde_json::Value>(&mut reader)
            .await
            .unwrap_err();

        assert!(matches!(error, TransportError::FrameTooLarge { .. }));
    }

    #[tokio::test]
    async fn a_cleanly_closed_socket_has_a_distinct_error() {
        let (writer, mut reader) = duplex(16);
        drop(writer);

        let error = read_message::<_, serde_json::Value>(&mut reader)
            .await
            .unwrap_err();

        assert!(matches!(error, TransportError::ConnectionClosed));
    }

    /// A controller that completes the handshake, records each request it
    /// reads, and answers with whatever `respond` returns for it.
    async fn scripted_controller(
        respond: impl Fn(&super::ClientMessage) -> Option<super::ServerMessage> + Send + 'static,
    ) -> (std::path::PathBuf, tokio::task::JoinHandle<TransportError>) {
        use waldo_protocol::{Capabilities, ConnectionId, ServerMessage};
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let directory = std::env::temp_dir().join(format!(
            "waldo-socket-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("controller.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let peer = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let hello: super::ClientMessage = read_message(&mut stream).await.unwrap();
            write_message(
                &mut stream,
                &ServerMessage::Connected {
                    request_id: hello.request_id(),
                    connection_id: ConnectionId::new(1),
                    capabilities: Capabilities::unavailable(),
                    live_desktop: None,
                },
            )
            .await
            .unwrap();
            loop {
                match read_message::<_, super::ClientMessage>(&mut stream).await {
                    Ok(request) => {
                        if let Some(response) = respond(&request) {
                            write_message(&mut stream, &response).await.unwrap();
                        }
                    }
                    Err(error) => return error,
                }
            }
        });
        (path, peer)
    }

    #[tokio::test(start_paused = true)]
    async fn a_partial_hello_reply_times_out_and_closes_the_socket() {
        use tokio::io::AsyncReadExt;
        use waldo_protocol::{ClientId, ClientMessage};

        let directory =
            std::env::temp_dir().join(format!("waldo-hello-test-{}", std::process::id()));
        std::fs::create_dir(&directory).unwrap();
        let path = directory.join("controller.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let hello: ClientMessage = read_message(&mut stream).await.unwrap();
            assert!(matches!(hello, ClientMessage::Hello { .. }));
            stream.write_u32(20).await.unwrap();
            stream.write_all(b"{").await.unwrap();
            let mut byte = [0];
            assert_eq!(stream.read(&mut byte).await.unwrap(), 0);
        });
        // A minute is the most a client may be held by a controller that
        // stopped part-way through its reply.
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            super::PipelinedControllerClient::connect(&path, ClientId::new("silent-test").unwrap()),
        )
        .await;
        std::fs::remove_dir_all(directory).unwrap();
        assert!(matches!(
            result,
            Ok(Err(TransportError::Handshake(message))) if message.contains("Hello deadline elapsed")
        ));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn hello_allows_the_controller_to_check_desktop_readiness() {
        use std::time::Duration;
        use waldo_protocol::{Capabilities, ClientId, ClientMessage, ConnectionId, ServerMessage};

        let directory =
            std::env::temp_dir().join(format!("waldo-hello-readiness-{}", std::process::id()));
        std::fs::create_dir(&directory).unwrap();
        let path = directory.join("controller.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let peer = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let hello: ClientMessage = read_message(&mut stream).await.unwrap();
            // A cold check starts a scope and a session bus within ten
            // seconds each, then makes two D-Bus calls it allows five
            // seconds each. The clock runs on its own from here.
            tokio::time::pause();
            tokio::time::sleep(Duration::from_secs(30)).await;
            write_message(
                &mut stream,
                &ServerMessage::Connected {
                    request_id: hello.request_id(),
                    connection_id: ConnectionId::new(1),
                    capabilities: Capabilities::unavailable(),
                    live_desktop: None,
                },
            )
            .await
            .unwrap();
        });
        let result =
            super::ControllerClient::connect(&path, ClientId::new("readiness").unwrap()).await;
        std::fs::remove_dir_all(directory).unwrap();
        assert_eq!(result.unwrap().connection_id(), ConnectionId::new(1));
        peer.await.unwrap();
    }

    fn query(id: u64) -> super::ClientMessage {
        super::ClientMessage::Query {
            request_id: waldo_protocol::RequestId::new(id),
            request: waldo_protocol::QueryRequest::default(),
        }
    }

    #[tokio::test]
    async fn a_stray_response_fails_waiting_and_later_requests_with_its_reason() {
        let (path, peer) = scripted_controller(|_| {
            Some(waldo_protocol::ServerMessage::Error {
                request_id: None,
                error: waldo_protocol::ProtocolError {
                    code: waldo_protocol::ErrorCode::Internal,
                    message: "controller lost track of the connection".into(),
                    retryable: false,
                },
            })
        })
        .await;
        let client = super::PipelinedControllerClient::connect(
            &path,
            waldo_protocol::ClientId::new("stray-response-test").unwrap(),
        )
        .await
        .unwrap();
        let deadline = std::time::Duration::from_secs(30);

        for id in [2, 3] {
            let error = tokio::time::timeout(deadline, client.request(query(id)))
                .await
                .expect("a request on a failed connection must not wait forever")
                .unwrap_err();
            let reason = match error {
                TransportError::OutcomeUnknown { reason } if id == 2 => reason,
                TransportError::ConnectionFailed(reason) if id == 3 => reason,
                error => panic!("request {id} had the wrong dispatch certainty: {error}"),
            };
            assert!(reason.contains("lost track of the connection"), "{reason}");
        }
        assert!(client.has_failed());
        let closed = tokio::time::timeout(deadline, peer)
            .await
            .expect("the peer saw EOF while the failed client was still held")
            .unwrap();
        assert!(
            matches!(closed, TransportError::ConnectionClosed),
            "{closed}"
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[tokio::test]
    async fn a_failed_write_ends_the_connection_while_the_controller_stays_silent() {
        use std::time::Duration;
        use tokio::io::Interest;
        use waldo_protocol::{Capabilities, ClientId, ConnectionId, ServerMessage};

        let directory =
            std::env::temp_dir().join(format!("waldo-failed-write-{}", std::process::id()));
        std::fs::create_dir(&directory).unwrap();
        let path = directory.join("controller.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let (refusing_tx, refusing) = tokio::sync::oneshot::channel();
        let peer = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let hello: super::ClientMessage = read_message(&mut stream).await.unwrap();
            write_message(
                &mut stream,
                &ServerMessage::Connected {
                    request_id: hello.request_id(),
                    connection_id: ConnectionId::new(1),
                    capabilities: Capabilities::unavailable(),
                    live_desktop: None,
                },
            )
            .await
            .unwrap();
            let first: super::ClientMessage = read_message(&mut stream).await.unwrap();
            assert_eq!(first, query(2));
            // The client's next write fails, and its reader is told nothing:
            // this end stays open for writing and never writes.
            let stream = stream.into_std().unwrap();
            stream.shutdown(std::net::Shutdown::Read).unwrap();
            let stream = tokio::net::UnixStream::from_std(stream).unwrap();
            refusing_tx.send(()).unwrap();
            while !stream
                .ready(Interest::WRITABLE)
                .await
                .unwrap()
                .is_write_closed()
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });
        let client = super::PipelinedControllerClient::connect(
            &path,
            ClientId::new("failed-write").unwrap(),
        )
        .await
        .unwrap();
        let deadline = Duration::from_secs(10);
        let first = client.send(query(2)).await;
        refusing.await.unwrap();

        let unsent = tokio::time::timeout(deadline, client.request(query(3)))
            .await
            .expect("a request that could not be written must be answered")
            .unwrap_err();
        assert!(
            matches!(unsent, TransportError::ConnectionFailed(_)),
            "{unsent}"
        );
        let lost = tokio::time::timeout(deadline, first.response())
            .await
            .expect("a request already written must not wait on a silent controller")
            .unwrap_err();
        assert!(
            matches!(lost, TransportError::OutcomeUnknown { .. }),
            "{lost}"
        );
        assert!(client.has_failed());
        tokio::time::timeout(deadline, peer)
            .await
            .expect("the reader held the failed connection open")
            .unwrap();
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn a_duplicate_in_flight_request_id_is_refused_alone() {
        // The controller never answers request 2, so it stays in flight, and
        // answers any other. It counts the request 2s that reach it.
        let twos = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (path, _peer) = scripted_controller({
            let twos = std::sync::Arc::clone(&twos);
            move |request| {
                if request.request_id() == waldo_protocol::RequestId::new(2) {
                    twos.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                (request.request_id() != waldo_protocol::RequestId::new(2)).then(|| {
                    waldo_protocol::ServerMessage::Error {
                        request_id: Some(request.request_id()),
                        error: waldo_protocol::ProtocolError::invalid_request("answered"),
                    }
                })
            }
        })
        .await;
        let client = super::PipelinedControllerClient::connect(
            &path,
            waldo_protocol::ClientId::new("duplicate-id-test").unwrap(),
        )
        .await
        .unwrap();
        let first = tokio::spawn({
            let client = client.clone();
            async move { client.request(query(2)).await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let error =
            tokio::time::timeout(std::time::Duration::from_secs(30), client.request(query(2)))
                .await
                .expect("a duplicate request must be refused at once")
                .unwrap_err();

        assert!(
            matches!(&error, TransportError::DuplicateRequestId(id) if id.get() == 2),
            "{error}"
        );
        assert!(!client.has_failed());
        let answered =
            tokio::time::timeout(std::time::Duration::from_secs(30), client.request(query(3)))
                .await
                .expect("a distinct request must still be answered")
                .unwrap();
        assert_eq!(
            answered.request_id(),
            Some(waldo_protocol::RequestId::new(3))
        );
        // Requests reach the controller in order, so request 3's answer
        // shows that the refused duplicate was never written.
        assert_eq!(twos.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert!(!first.is_finished());
        first.abort();
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[tokio::test]
    async fn partial_length_prefixes_are_framing_errors() {
        for length in 1..=3 {
            let mut bytes = &b"\0\0\0"[..length];
            let error = read_frame(&mut bytes).await.unwrap_err();
            assert!(
                matches!(error, TransportError::TruncatedFrame),
                "{length}: {error}"
            );
        }
    }

    /// A byte sink that fails at a chosen byte boundary or at flush. It never
    /// fabricates a transport classification: the real writer decides that.
    struct FailingWriter {
        bytes: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
        limit: usize,
        fail_flush: bool,
    }

    impl tokio::io::AsyncWrite for FailingWriter {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            bytes: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            let mut written = self.bytes.lock().unwrap();
            let count = bytes.len().min(self.limit.saturating_sub(written.len()));
            if count == 0 {
                return std::task::Poll::Ready(Err(std::io::Error::from(
                    std::io::ErrorKind::BrokenPipe,
                )));
            }
            written.extend_from_slice(&bytes[..count]);
            std::task::Poll::Ready(Ok(count))
        }
        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(if self.fail_flush {
                Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe))
            } else {
                Ok(())
            })
        }
        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    async fn failed_write(
        limit: usize,
        fail_flush: bool,
    ) -> (TransportError, TransportError, Vec<u8>) {
        let bytes = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (tx, rx) = tokio::sync::mpsc::channel(2);
        let (first_tx, first_rx) = tokio::sync::oneshot::channel();
        let (queued_tx, queued_rx) = tokio::sync::oneshot::channel();
        tx.send(super::PendingRequest {
            message: query(2),
            response: first_tx,
        })
        .await
        .unwrap();
        tx.send(super::PendingRequest {
            message: query(3),
            response: queued_tx,
        })
        .await
        .unwrap();
        drop(tx);
        super::write_requests(
            FailingWriter {
                bytes: bytes.clone(),
                limit,
                fail_flush,
            },
            rx,
            super::SharedConnection::default(),
        )
        .await;
        let first = first_rx.await.unwrap().unwrap_err();
        let queued = queued_rx.await.unwrap().unwrap_err();
        let written = bytes.lock().unwrap().clone();
        (first, queued, written)
    }

    #[tokio::test]
    async fn incomplete_prefix_and_body_writes_are_not_dispatched() {
        for limit in [2, 5] {
            let (first, queued, bytes) = failed_write(limit, false).await;
            assert!(
                read_message::<_, super::ClientMessage>(&mut bytes.as_slice())
                    .await
                    .is_err()
            );
            assert!(
                matches!(first, TransportError::ConnectionFailed(_)),
                "{first}"
            );
            assert!(
                matches!(queued, TransportError::ConnectionFailed(_)),
                "{queued}"
            );
        }
    }

    #[tokio::test]
    async fn a_flush_failure_after_a_complete_frame_has_an_unknown_outcome() {
        let (first, queued, bytes) = failed_write(usize::MAX, true).await;
        let decoded: super::ClientMessage = read_message(&mut bytes.as_slice()).await.unwrap();
        assert_eq!(decoded, query(2));
        assert!(
            matches!(first, TransportError::OutcomeUnknown { .. }),
            "{first}"
        );
        assert!(
            matches!(queued, TransportError::ConnectionFailed(_)),
            "{queued}"
        );
    }

    /// A byte sink that takes `limit` bytes and then never takes another,
    /// as a socket whose peer has stopped reading.
    struct StalledWriter {
        bytes: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
        limit: usize,
    }

    impl tokio::io::AsyncWrite for StalledWriter {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            bytes: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            let mut written = self.bytes.lock().unwrap();
            let count = bytes.len().min(self.limit.saturating_sub(written.len()));
            if count == 0 {
                return std::task::Poll::Pending;
            }
            written.extend_from_slice(&bytes[..count]);
            std::task::Poll::Ready(Ok(count))
        }
        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn a_reader_failure_abandons_an_unfinished_frame_and_sends_nothing_more() {
        let bytes = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let connection = super::SharedConnection::default();
        let (tx, rx) = tokio::sync::mpsc::channel(2);
        let writer = tokio::spawn(super::write_requests(
            StalledWriter {
                bytes: bytes.clone(),
                limit: 6,
            },
            rx,
            connection.clone(),
        ));
        let (first_tx, first_rx) = tokio::sync::oneshot::channel();
        tx.send(super::PendingRequest {
            message: query(2),
            response: first_tx,
        })
        .await
        .unwrap();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
        while connection.lock().await.writing.is_none() || bytes.lock().unwrap().len() < 6 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the frame was never begun"
            );
            tokio::task::yield_now().await;
        }

        let (later_tx, later_rx) = tokio::sync::oneshot::channel();
        tx.send(super::PendingRequest {
            message: query(3),
            response: later_tx,
        })
        .await
        .unwrap();
        connection
            .lock()
            .await
            .fail("reader lost the connection".into());
        tokio::time::timeout(std::time::Duration::from_secs(30), writer)
            .await
            .expect("the writer must stop writing a frame the failure abandoned")
            .unwrap();

        for (id, response) in [(2, first_rx), (3, later_rx)] {
            let error = response.await.unwrap().unwrap_err();
            assert!(
                matches!(&error, TransportError::ConnectionFailed(reason) if reason.contains("reader lost")),
                "request {id} must be answered as unsent: {error}"
            );
        }
        assert_eq!(
            bytes.lock().unwrap().len(),
            6,
            "nothing more may be written after the failure"
        );
    }

    #[tokio::test]
    async fn reader_failure_answers_every_written_request_as_unknown() {
        let mut state = super::ConnectionState::default();
        let (tx, rx) = tokio::sync::oneshot::channel();
        state.pending.insert(waldo_protocol::RequestId::new(2), tx);
        state.fail("reader lost the connection".into());
        let error = rx.await.unwrap().unwrap_err();
        assert!(
            matches!(error, TransportError::OutcomeUnknown { .. }),
            "{error}"
        );
    }

    #[test]
    fn frame_limit_covers_an_uncompressed_target_output_after_base64_expansion() {
        let rgba_bytes: usize = 3840 * 2160 * 4;
        let base64_ceiling = rgba_bytes.div_ceil(3) * 4;

        assert!(MAX_FRAME_BYTES > base64_ceiling);
    }
}
