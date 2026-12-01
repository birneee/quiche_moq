//! MoQ over the browser's WebTransport: [`connect`] as a client. The MoQ version is negotiated as the
//! WebTransport protocol. Sessions stay on their thread.
#![cfg(target_family = "wasm")]

use moq_core::{Config, LocalDropQueue};
pub use moq_core_async::{CompleteObject, Error as SessionError, JitterBuffer, ObjectOptions};
pub use moq_web_transport::{ConnectError, Trust};
use moq_web_transport::SessionTransport;
pub use web_transport_wasm::Session;
use web_transport_wasm::ClientBuilder;

pub type MoqSession = moq_core_async::MoqSession<LocalDropQueue>;
pub type MoqTrack = moq_core_async::MoqTrack<LocalDropQueue>;
pub type Requests = moq_core_async::Requests<LocalDropQueue>;
pub type SubscribeRequest = moq_core_async::SubscribeRequest<LocalDropQueue>;
pub use moq_core_async::{Publication, Track};

/// Connects to the MoQ server at `url` (`https://host:port/path`).
/// Returns the session and the server's requests, dropping those rejects them.
/// - a browser has no `Trust::Insecure`
pub async fn connect(url: &str, trust: Trust) -> Result<(MoqSession, Requests), ConnectError> {
    let url: url::Url = url.parse().map_err(ConnectError::transport)?;
    let client = ClientBuilder::new().with_protocols(moq_web_transport::protocols());
    let client = match trust {
        Trust::SystemRoots => client.with_system_roots(),
        Trust::CertificateHashes(hashes) => client.with_server_certificate_hashes(hashes.iter().map(|hash| hash.to_vec()).collect()),
        Trust::Insecure => return Err(ConnectError::transport("a browser verifies the certificate")),
    };
    let session = client.connect(url).await.map_err(ConnectError::transport)?;
    let config = moq_web_transport::config(&session);
    connect_session(session, config).await
}

/// [`connect`] over a WebTransport session the caller opened, e.g. to keep its JS object or to choose the
/// MoQ version by `config`.
pub async fn connect_session(session: Session, config: Config) -> Result<(MoqSession, Requests), ConnectError> {
    let transport = SessionTransport::client(session);
    let (session, requests, driver) = MoqSession::connect(transport, config).await.map_err(ConnectError::from)?;
    wasm_bindgen_futures::spawn_local(driver);
    Ok((session, requests))
}
