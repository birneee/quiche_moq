#![doc = include_str!("../README.md")]
// TODO TLS and WebSocket by qmux::tls and qmux::ws

pub use moq_core_async::{CompleteObject, Error as SessionError, JitterBuffer, MoqSession, MoqTrack, ObjectOptions, Publication, Requests, SubscribeRequest, Track};
pub use moq_web_transport::ConnectError;
use moq_web_transport::tasks::TaskSession;
use moq_web_transport::tokio::spawn;
use tokio::net::{TcpStream, ToSocketAddrs};

fn config() -> qmux::tcp::Config {
    qmux::tcp::Config::new(qmux::Version::QMux01).protocols(moq_web_transport::protocols())
}

/// Connects to the MoQ server at the TCP address `addr`.
/// Returns the session and the server's requests, dropping those rejects them.
pub async fn connect(addr: impl ToSocketAddrs) -> Result<(MoqSession, Requests), ConnectError> {
    let session = config().connect(addr).await.map_err(ConnectError::transport)?;
    // qmux has only the async traits
    moq_web_transport::tokio::connect(TaskSession::new(session, spawn)).await
}

/// A MoQ session on an accepted TCP `stream`, and its client's requests.
pub async fn accept(stream: TcpStream) -> Result<(MoqSession, Requests), ConnectError> {
    let session = config().accept(stream).await.map_err(ConnectError::transport)?;
    moq_web_transport::tokio::accept(TaskSession::new(session, spawn))
}
