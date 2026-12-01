#![doc = include_str!("../README.md")]

pub use moq_core_async::{CompleteObject, Error as SessionError, JitterBuffer, MoqSession, MoqTrack, ObjectOptions, Publication, Requests, SubscribeRequest, Track};
pub use moq_web_transport::ConnectError;
use moq_web_transport::tasks::TaskSession;
use moq_web_transport::tokio::spawn;
pub use web_transport_iroh::iroh;
use web_transport_iroh::iroh::{Endpoint, EndpointAddr};
use web_transport_iroh::{Client, QuicRequest};

/// The ALPNs of an endpoint that accepts MoQ sessions, for `iroh::endpoint::Builder::alpns`.
pub fn alpns() -> Vec<Vec<u8>> {
    moq_web_transport::protocols().into_iter().map(String::into_bytes).collect()
}

// web-transport-iroh has only the async traits
fn session(session: web_transport_iroh::Session) -> TaskSession<web_transport_iroh::Session, fn(moq_web_transport::tasks::Task)> {
    TaskSession::new(session, spawn)
}

/// Connects to the endpoint at `addr` with the newest MoQ version.
/// Returns the session and the peer's requests, dropping those rejects them.
pub async fn connect(endpoint: &Endpoint, addr: impl Into<EndpointAddr>) -> Result<(MoqSession, Requests), ConnectError> {
    let alpn = moq_web_transport::protocols().swap_remove(0);
    let connected = Client::new(endpoint.clone()).connect_quic(addr, alpn.as_bytes()).await.map_err(ConnectError::transport)?;
    moq_web_transport::tokio::connect(session(connected)).await
}

/// The next session a peer opens and its requests, `None` once the endpoint closed. A connection that fails
/// to set up is skipped.
pub async fn accept(endpoint: &Endpoint) -> Option<(MoqSession, Requests)> {
    loop {
        let connection = endpoint.accept().await?.await;
        if let Some(accepted) = moq_web_transport::tokio::accepted(connection.map(|connection| session(QuicRequest::accept(connection).ok()))) {
            return Some(accepted);
        }
    }
}
