#![doc = include_str!("../README.md")]

use std::net::SocketAddr;

pub use moq_core_async::{CompleteObject, Error as SessionError, JitterBuffer, MoqSession, MoqTrack, ObjectOptions, Publication, Requests, SubscribeRequest, Track};
pub use moq_web_transport::{ConnectError, Trust};
use web_transport_quiche::proto::{ConnectRequest, ConnectResponse};
pub use web_transport_quiche::{CertificateDer, PrivateKeyDer};
use web_transport_quiche::{ClientBuilder, ServerBuilder, Settings};

/// Connects to the MoQ server at `url` (`https://host:port/path`).
/// Returns the session and the server's requests, dropping those rejects them.
pub async fn connect(url: &str, trust: Trust) -> Result<(MoqSession, Requests), ConnectError> {
    let url: url::Url = url.parse().map_err(ConnectError::transport)?;
    let client = match trust {
        Trust::SystemRoots => ClientBuilder::new(),
        Trust::CertificateHashes(hashes) => ClientBuilder::new().with_server_certificate_hashes(hashes),
        Trust::Insecure => {
            let mut settings = Settings::default();
            settings.verify_peer = false;
            ClientBuilder::new().with_settings(settings)
        }
    };
    let request = ConnectRequest::new(url).with_protocols(moq_web_transport::protocols());
    let connecting = client.connect(request).await.map_err(ConnectError::transport)?;
    let session = connecting.established().await.map_err(ConnectError::transport)?;
    moq_web_transport::tokio::connect(session).await
}

/// Accepts MoQ sessions.
pub struct Server(web_transport_quiche::Server);

impl Server {
    /// Listens on `addr` with the TLS certificate `chain` and its `key`.
    pub fn bind(addr: SocketAddr, chain: Vec<CertificateDer<'static>>, key: PrivateKeyDer<'static>) -> Result<Self, ConnectError> {
        let server = ServerBuilder::default().with_bind(addr).map_err(ConnectError::transport)?;
        server.with_single_cert(chain, key).map(Self).map_err(ConnectError::transport)
    }

    pub fn local_addr(&self) -> Result<SocketAddr, ConnectError> {
        self.0.local_addrs().first().copied().ok_or_else(|| ConnectError::transport("not bound"))
    }

    /// The next session and its client's requests, `None` once the endpoint closed. A connection that fails
    /// to set up is skipped.
    pub async fn accept(&mut self) -> Option<(MoqSession, Requests)> {
        loop {
            let request = self.0.accept().await?;
            let protocol = moq_web_transport::select_protocol(request.request.protocols.iter().map(String::as_str)).map(str::to_owned);
            let response = protocol.into_iter().fold(ConnectResponse::default(), ConnectResponse::with_protocol);
            if let Some(accepted) = moq_web_transport::tokio::accepted(request.respond(response).await) {
                return Some(accepted);
            }
        }
    }
}
