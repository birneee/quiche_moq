/// The API of a backend crate over web-transport-quinn or a fork with its API: `connect` and `Server`,
/// on tokio. `$session` turns the backend's session into a [`web_transport_trait::poll::Session`].
#[macro_export]
macro_rules! quinn_api {
    ($backend:ident, $session:expr) => {
        use std::net::SocketAddr;

        use $backend::proto::{ConnectRequest, ConnectResponse};
        use $backend::{ClientBuilder, ServerBuilder};
        pub use $crate::__private::moq_core_async::{CompleteObject, Error as SessionError, JitterBuffer, MoqSession, MoqTrack, ObjectOptions, Publication, Requests, SubscribeRequest, Track, TrackStats};
        pub use $crate::__private::rustls_pki_types::{CertificateDer, PrivateKeyDer};
        pub use $crate::{ConnectError, Trust};

        /// Connects to the MoQ server at `url` (`https://host:port/path`).
        /// Returns the session and the server's requests, dropping those rejects them.
        pub async fn connect(url: &str, trust: Trust) -> Result<(MoqSession, Requests), ConnectError> {
            let url: $crate::__private::url::Url = url.parse().map_err(ConnectError::transport)?;
            let client = match trust {
                Trust::SystemRoots => ClientBuilder::new().with_system_roots(),
                Trust::CertificateHashes(hashes) => ClientBuilder::new().with_server_certificate_hashes(hashes.iter().map(|hash| hash.to_vec()).collect()),
                Trust::Insecure => ClientBuilder::new().dangerous().with_no_certificate_verification(),
            }
            .map_err(ConnectError::transport)?;
            let request = ConnectRequest::new(url).with_protocols($crate::protocols());
            let session = client.connect(request).await.map_err(ConnectError::transport)?;
            $crate::tokio::connect(($session)(session)).await
        }

        /// Accepts MoQ sessions.
        pub struct Server($backend::Server);

        impl Server {
            /// Listens on `addr` with the TLS certificate `chain` and its `key`.
            pub fn bind(addr: SocketAddr, chain: Vec<CertificateDer<'static>>, key: PrivateKeyDer<'static>) -> Result<Self, ConnectError> {
                ServerBuilder::new().with_addr(addr).with_certificate(chain, key).map(Self).map_err(ConnectError::transport)
            }

            pub fn local_addr(&self) -> Result<SocketAddr, ConnectError> {
                self.0.local_addr().map_err(ConnectError::transport)
            }

            /// The next session and its client's requests, `None` once the endpoint closed. A connection
            /// that fails to set up is skipped.
            pub async fn accept(&mut self) -> Option<(MoqSession, Requests)> {
                loop {
                    let request = self.0.accept().await?;
                    let protocol = $crate::select_protocol(request.protocols.iter().map(String::as_str)).map(str::to_owned);
                    let response = protocol.into_iter().fold(ConnectResponse::default(), ConnectResponse::with_protocol);
                    if let Some(accepted) = $crate::tokio::accepted(request.respond(response).await.map($session)) {
                        return Some(accepted);
                    }
                }
            }
        }
    };
}
