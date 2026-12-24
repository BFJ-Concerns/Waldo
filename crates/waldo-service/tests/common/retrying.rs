//! Requests to a desktop whose compositor may be slow to answer.

use std::time::{Duration, Instant};

use waldo_protocol::{ClientMessage, ErrorCode, ServerMessage};
use waldo_socket::ControllerClient;

/// Sends a request, asking again while it is refused whole, before anything
/// ran, in a way that says a retry can help: a compositor can miss a deadline
/// on a busy machine.
pub async fn request_retrying(
    client: &mut ControllerClient,
    message: &ClientMessage,
) -> ServerMessage {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match client.request(message).await.unwrap() {
            ServerMessage::Error { error, .. }
                if error.retryable
                    && error.code != ErrorCode::Internal
                    && !error.message.contains("may have executed")
                    && Instant::now() < deadline =>
            {
                eprintln!("refused, asking again: {error:?}");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            reply => return reply,
        }
    }
}
