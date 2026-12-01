#![doc = include_str!("../README.md")]

pub mod session;

use std::net::SocketAddr;

use compio_quic::Endpoint;
use moq_core::LocalDropQueue;
pub use moq_core_async::{CompleteObject, Error as SessionError, JitterBuffer, ObjectOptions};
pub use moq_web_transport::{protocols, ConnectError};

pub type MoqSession = moq_core_async::MoqSession<LocalDropQueue>;
pub type MoqTrack = moq_core_async::MoqTrack<LocalDropQueue>;
pub type Requests = moq_core_async::Requests<LocalDropQueue>;
pub type SubscribeRequest = moq_core_async::SubscribeRequest<LocalDropQueue>;
pub use moq_core_async::{Publication, Track};

/// Connects to the MoQ server at `addr`, its certificate for `server_name`.
/// Returns the session and the server's requests, dropping those rejects them.
pub async fn connect(endpoint: &Endpoint, addr: SocketAddr, server_name: &str) -> Result<(MoqSession, Requests), ConnectError> {
    let connecting = endpoint.connect(addr, server_name, None).map_err(ConnectError::transport)?;
    let connection = connecting.await.map_err(ConnectError::transport)?;
    let (session, requests, driver) = moq_web_transport::connect(session::Session::new(connection)).await?;
    compio_runtime::spawn(driver).detach();
    Ok((session, requests))
}

/// The next session a client opens and its requests, `None` once the endpoint closed. A connection that
/// fails to set up is skipped.
pub async fn accept(endpoint: &Endpoint) -> Option<(MoqSession, Requests)> {
    loop {
        let connection = endpoint.wait_incoming().await?.await;
        if let Some((session, requests, driver)) = moq_web_transport::accepted(connection.map(session::Session::new)) {
            compio_runtime::spawn(driver).detach();
            return Some((session, requests));
        }
    }
}
